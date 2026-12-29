'use strict'
// One explicitly opted-in workspace/account per origin. Keep the identity
// check in the same transaction as each write so stale tabs cannot repopulate
// the cache after a user clears it or changes accounts.
let deviceDb, deviceOptIn=false, syncKey, outbox=[], draining=false
const devices = typeof BroadcastChannel==='function' ? new BroadcastChannel('relay-device') : null
function database() {
  if (!deviceDb) deviceDb=new Promise((resolve,reject)=>{
    const request=indexedDB.open('relay-local-v1',1)
    request.onupgradeneeded=()=>request.result.createObjectStore('records')
    request.onsuccess=()=>resolve(request.result)
    request.onerror=()=>reject(request.error)
  })
  return deviceDb
}
async function record(run, checked=true) {
  const db=await database()
  return new Promise((resolve,reject)=>{
    const tx=db.transaction('records','readwrite')
    const table=tx.objectStore('records')
    const owner=table.get('account')
    let request
    owner.onsuccess=()=>{
      if (checked && owner.result?.key!==syncKey) {tx.abort();return}
      request=run(table,owner.result)
    }
    tx.oncomplete=()=>resolve(request?.result)
    tx.onabort=()=>reject(new Error('Local storage unavailable or account changed'))
  })
}
function storedAccount() {
  return record(t=>t.get('account'),false)
}
async function clearLocal(key=syncKey) {
  await record((t,account)=>{if(account?.key===key)t.clear()},false)
  deviceOptIn=false
  outbox=[]
  devices?.postMessage({clear:key})
  statusLine()
}
async function loadDevice(user,offline=false) {
  me=user.me
  syncKey=user.syncKey
  if (!window.indexedDB) return
  try {
    const previous=await storedAccount()
    if (previous && previous.key!==syncKey) await clearLocal(previous.key)
    deviceOptIn=previous?.key===syncKey
    if (deviceOptIn) await readOutbox()
  } catch(e) {if (offline) throw e}
}
function snapshotKey(r,parent) {return `room:${r}:${parent||0}`}
async function remember(next,r,parent,before=null) {
  if (!deviceOptIn || next.syncKey!==syncKey) return
  try {
    // Keep the directory in one place so revoked rooms disappear from
    // all offline views, including previously saved threads.
    const snapshot={feed:next.feed,thread:next.thread,connectedAgents:next.agents}
    await record(t=>{
      const previous=t.get('recent')
      previous.onsuccess=()=>{
        const visible=new Set(next.rooms.map(c=>c.id))
        for (const c of previous.result?.rooms||[]) {
          if (!visible.has(c.id)) t.delete(IDBKeyRange.bound('room:'+c.id+':','room:'+c.id+':~'))
        }
      }
      if (!before) {
        if (parent) t.put(snapshot,snapshotKey(r,parent))
        t.put({...snapshot,thread:[]},snapshotKey(r,null))
      }
      t.put({room:r,rooms:next.rooms,sidebar:next.sidebar,people:next.people,emoji:next.emoji,me,edit:next.edit,owner:next.owner,
        local:next.local,syncKey,online:[],typing:[],feed:[],thread:[],agents:[]},'recent')
    })
  } catch {toast('Could not refresh the offline copy. Check device storage.')}
}
async function cached(r,parent) {
  const info=await record(t=>t.get('recent'))
  if (!info) return null
  const view=await record(t=>t.get(snapshotKey(r,parent)))
  const channel=view || await record(t=>t.get(snapshotKey(r,null)))
  if (!info.rooms.some(c=>c.id===r)) return null
  return {...info,...channel,agents:info.local?channel?.connectedAgents||[]:[],rooms:info.rooms,people:info.people,edit:info.edit,
    offlineMiss:!channel, threadMiss:!!parent&&!view, more:false}
}
async function worker() {
  if (!isSecureContext || !navigator.serviceWorker) throw new Error('Open Relay over HTTPS or localhost on a supported browser.')
  if (location.pathname.startsWith('/app/')) throw new Error('Open Relay on its own grain address for offline use.')
  await navigator.serviceWorker.register('./worker.js',{scope:'./'})
  return Promise.race([navigator.serviceWorker.ready,new Promise((_,reject)=>setTimeout(()=>reject(new Error('Could not install the offline app. Reconnect and try again.')),12000))])
}
async function enableOffline() {
  if (!connected) throw new Error('Connect to save an offline copy.')
  if (before) throw new Error('Return to the latest messages before saving.')
  await worker()
  await record((t,account)=>{if(!account)t.put({key:syncKey,me,syncKey},'account')},false)
  if ((await storedAccount())?.key!==syncKey) throw new Error('Account changed. Reload before enabling offline access.')
  deviceOptIn=true
  await remember(state,room,thread)
  if (!(await storedAccount()) || !await record(t=>t.get('recent'))) throw new Error('Offline copy failed')
  devices?.postMessage({refresh:syncKey})
  statusLine()
}
async function readOutbox() {
  if (!deviceOptIn) return
  outbox=(await record(t=>t.getAll(IDBKeyRange.bound('out:','out:~')))).sort((a,b)=>a.created-b.created)
  statusLine()
}
async function queueMessage(data) {
  if (!deviceOptIn) throw new Error('Enable offline access while online to queue messages.')
  const entry={...data,me,syncKey,created:Date.now()}
  await record(t=>t.put(entry,'out:'+data.nonce))
  await readOutbox()
  devices?.postMessage({refresh:syncKey})
  if (connected) drain()
}
async function discard(nonce) {
  await record(t=>t.delete('out:'+nonce))
  await readOutbox()
  devices?.postMessage({refresh:syncKey})
}
async function drain() {
  if (!deviceOptIn||!connected||draining||!outbox.length) return
  draining=true
  let sent=false
  try {
    for (;;) {
      await readOutbox()
      const message=outbox.find(item=>!item.error)
      if (!message || !connected || message.syncKey!==syncKey || message.me!==me) break
      try {
        // Server validates the workspace key and the live account + rights.
        // A lost response or a second tab reuses exactly the same nonce.
        await api('send',message)
        await discard(message.nonce)
        sent=true
      } catch(e) {
        if (![400,403,413].includes(e.status)) {setConnection(false);break}
        message.error=e.message
        await record(t=>t.put(message,'out:'+message.nonce))
      }
    }
  } catch(e) {report(e)}
  finally {draining=false;if(sent)refresh()}
}
function statusLine() {
  const el=$('#connection')
  if (!el || !state) return
  el.hidden=connected&&!outbox.length
  const failed=outbox.some(m=>m.error)
  el.textContent=[connected?'':'Offline',outbox.length?`${outbox.length} in outbox`:'',
    failed?'Review failed messages':'',!connected&&!deviceOptIn?'Drafts only':''].filter(Boolean).join(' · ')
}
function showOutbox() {
  show('Outbox',`<div class="pad">${outbox.map(m=>`<div class="queued">
    <b>${esc(channel(m.room)?label(channel(m.room)):'Conversation')} ${m.parent?'· Reply':''}</b>
    <p>${esc(m.body||m.file?.name)}</p>
    <small>${esc(m.error || (connected?'Sending…':'Waiting for connection'))}</small>
    <footer>${m.error?`<button data-act="retry" data-nonce="${esc(m.nonce)}">Retry</button>`:''}
    <button data-act="discard" data-nonce="${esc(m.nonce)}">Discard</button></footer>
  </div>`).join('')||'All caught up.'}<div id="error" role="alert"></div></div>`)
}
devices?.addEventListener('message',async e=>{
  if (e.data.clear===syncKey && syncKey) {
    deviceOptIn=false
    outbox=[]
    statusLine()
    if (!connected) location.reload()
  } else if (e.data.refresh && e.data.refresh===syncKey) {
    try {deviceOptIn=(await storedAccount())?.key===syncKey;await readOutbox()} catch {}
  }
})
window.addEventListener('online',()=>{if(me)refresh();else begin()})
window.addEventListener('offline',()=>{if(me)refresh()})
navigator.serviceWorker?.addEventListener('message',e=>{
  if (/^#room\/\d+(\/\d+)?$/.test(e.data?.open)) {location.hash=e.data.open;openHash()}
})

async function deviceSettings() {
  const mode=current().alerts
  const appleMobile=/iPad|iPhone|iPod/.test(navigator.userAgent)||(navigator.platform==='MacIntel'&&navigator.maxTouchPoints>1)
  const install=appleMobile&&!navigator.standalone&&!matchMedia('(display-mode: standalone)').matches
  const modes=isDM(current())?[['mentions','Direct messages'],['off','Muted']]:
    [['all','All messages'],['mentions','Mentions & replies'],['off','Muted']]
  show('Notifications & offline',`<div class="pad settings">
    <h3>${icon('bell')} ${esc(label(current()))}</h3>
    <div class="levels">${modes.map(([value,name])=>`<button ${connected?'':'disabled'} class="${value===mode?'selected':''}" data-act="alert-level" data-level="${value}">${name}</button>`).join('')}</div>
    <p>${isDM(current())?'Alerts never include message text.':'Get alerts for @mentions and replies to threads you joined, or choose all messages.'}</p>
    <hr><h3>${icon('phone')} Mobile push</h3>
    ${!state.local?`<p>In Darude, open Account → Notifications. Enable this device and turn on this Relay grain. On iPhone or iPad, launch Darude from the Home Screen.</p>`:
      install?'<p>Use Share → Add to Home Screen in Safari. Open Relay from its icon to enable notifications.</p>':
      '<div id="push-control"><p>Checking device…</p></div>'}
    <hr><h3>${icon('cloud')} Offline access</h3>
    <p>${deviceOptIn?'Recent conversations are saved on this device. Queued messages send when Relay reconnects.':'Save the latest 60 posts in channels and DMs you open, plus threads you visit. Anyone using this browser can read saved copies while offline. Use a trusted device.'}</p>
    <button class="primary" data-act="offline">${deviceOptIn?'Remove offline copies':'Make available offline'}</button>
    ${outbox.length?`<button class="primary" data-act="outbox">Outbox (${outbox.length})</button>`:''}
    <div role="alert" id="error"></div>
  </div>`)
  const control=$('#push-control')
  if (!control) return
  if (!connected || !navigator.serviceWorker || !window.PushManager || !window.Notification) {
    control.innerHTML='<p>Open Relay online over HTTPS in a browser with Web Push.</p>'
    return
  }
  const registration=await navigator.serviceWorker.getRegistration()
  const subscription=await registration?.pushManager.getSubscription()
  const info=await api('alerts',{room,subscription})
  control.innerHTML=`<p>${info.enabled?'This browser receives notifications.':'Receive alerts even when Relay is closed.'}</p>
    <button class="primary" data-act="push" data-enable="${!info.enabled}">${info.enabled?'Disable on this device':'Enable on this device'}</button>`
}
async function changePush(enable) {
  if (enable && await Notification.requestPermission()!=='granted') throw new Error('Allow notifications for Relay in browser settings.')
  const registration=await worker()
  let sub=await registration.pushManager.getSubscription()
  if (enable && !sub) {
    const {key}=await api('alerts',{room})
    sub=await registration.pushManager.subscribe({userVisibleOnly:true,applicationServerKey:key})
  }
  await api('alerts',{room,enable,subscription:sub})
  if (!enable && sub) await sub.unsubscribe()
  await deviceSettings()
}

let agentChoices=[]
async function agentSettings() {
  const list=state.agents
  show(`Agents in ${label(current())}`,`<div class="pad settings">
    ${list.map(a=>`<div class="agent-row">${icon('bot',25)}<div><b>${esc(a.name)}</b>
      <small>@${esc(a.handle)} · ${a.shared?'All editors':'Owner only'}</small></div>
      ${state.edit&&(state.owner||a.shared)?btn('ask','chat','Ask agent',a.bot):''}
      ${state.owner?btn('kick','x','Remove agent',a.bot):''}</div>`).join('')}
    <p>${list.length?'Start a message with an agent’s @handle to ask it a question. It answers in the thread.':'No agents in this channel yet.'}</p>
    <div id="agent-list"></div>
    <div id="error" role="alert"></div>
  </div>`)
  if (!state.owner) return
  const container=$('#agent-list')
  agentChoices=(await api('agents',{room})).filter(item=>!list.some(a=>a.name===item.name))
  if (!agentChoices.length) {
    if (!list.length) container.innerHTML='<p>Configure a model endpoint on this server to connect an assistant.</p>'
    return
  }
  container.innerHTML='<hr><h3>Add to channel</h3>'+agentChoices.map((item,i)=>`<button class="row member" data-act="add-agent" data-id="${i}">
    ${icon('bot',24)}<span>${esc(item.name)}<small>Connected model</small></span>${icon('plus')}</button>`).join('')
}
function addAgent(i) {
  const choice=agentChoices[i]
  const suggested=choice.name.toLowerCase().replace(/[^a-z0-9_-]+/g,'-').slice(0,32)
  form(`Add ${choice.name}`,'agent',`<input type="hidden" name="add" value="${esc(choice.key)}">
   <label>Mention handle<input name="handle" value="${esc(suggested)}" required maxlength="32"></label>
   <p>Only the text after a leading @mention goes to this agent. Its answer is visible to everyone in the channel. The configured model provider receives the request.</p>
   <label class="allow"><input type="checkbox" name="shared"> Allow all workspace members to ask this agent</label>`,'Add to channel')
}
async function deviceAction(action,el,id) {
  const nonce=el.dataset.nonce
  switch(action) {
    case 'settings': return deviceSettings()
    case 'push': el.disabled=true;try{await changePush(el.dataset.enable==='true')}finally{el.disabled=false}break
    case 'alert-level':
      await api('alerts',{room,level:el.dataset.level})
      current().alerts=el.dataset.level
      refresh()
      return deviceSettings()
    case 'offline':
      if (deviceOptIn && outbox.length) return showOutbox()
      el.disabled=true
      try {
        if (deviceOptIn) {await clearLocal();if (!connected) {location.reload();return}}
        else await enableOffline()
        return deviceSettings()
      } finally {el.disabled=false}
    case 'outbox': return outbox.length?showOutbox():deviceSettings()
    case 'discard':
      await discard(nonce)
      render()
      return showOutbox()
    case 'retry': {
      const item=outbox.find(m=>m.nonce===nonce)
      if (item) {
        delete item.error
        await record(t=>t.put(item,'out:'+nonce))
        modal.close()
        refresh()
      }
      break
    }
    case 'agents': return agentSettings()
    case 'add-agent': return addAgent(id)
    case 'kick': await api('agents',{room,remove:id});modal.close();refresh();break
    case 'ask': {
      const agent=state.agents.find(a=>a.bot===id)
      modal.close()
      const box=$('#composer .compose')
      $('textarea',box).setSelectionRange(0,0)
      insert(box,`@${agent.handle} `)
      break
    }
  }
}

begin()
