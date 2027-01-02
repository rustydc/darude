const $ = selector => document.querySelector(selector)
const root = $('#screen'), error = $('#error')
let busy = false, refreshing = false

function element(tag, text = '', style = '') {
  const node = document.createElement(tag)
  node.textContent = text
  node.className = style
  return node
}
function block(style = '') {
  const section = element('section', '', style)
  root.append(section)
  return section
}
function button(label, run, style = '') {
  const el = element('button', label, style)
  el.onclick = () => task(run)
  return el
}
function actions(parent, ...buttons) {
  const el = element('div', '', 'actions')
  el.append(...buttons)
  parent.append(el)
}
function line(parent, label, value) {
  const el = element('div', '', 'line')
  el.append(element('small',label),element('strong',value))
  parent.append(el)
}
function message(text) {
  error.hidden = !text
  error.textContent = text || ''
}
async function request(path, body) {
  const response = await fetch('./'+path, body ? {
    method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(body)
  } : {})
  const data = await response.json()
  if (!response.ok) throw new Error(data.error || 'Request failed.')
  return data
}
const act = (action, fields={}) => request('action', {action,...fields})
async function task(run) {
  if (busy) return
  busy = true
  message('')
  root.inert = true
  $('#busy').hidden = false
  try { await run() }
  catch (e) {
    message(e.message)
    if (!root.childElementCount) root.append(button('Try again',refresh))
  } finally {
    root.inert = false
    $('#busy').hidden = true
    busy = false
  }
}
async function apply(action,fields) {
  try { await show(await act(action,fields)) }
  catch (e) {
    if (['connect','resolve','run'].includes(action)) await refresh()
    throw e
  }
}
function status(label, live=false) {
  $('#status').textContent = label
  $('#status').classList.toggle('live',live)
}

function welcome() {
  const s = block('hero')
  s.append($('#art').content.cloneNode(true),element('h1','Bring your lists together'),
    element('p','Connect a Skylight frame to Darude. Sync a shopping list with Jot or give an agent access to specific household tasks.'))
  actions(s,button('Connect Skylight',begin,'primary'))
  const guide = block()
  guide.append(element('h2','Your account, your controls'),
    element('p','Sign in on Skylight. This unofficial bridge stores the account tokens in this grain. Only the grain owner can connect a frame and choose what syncs.'),
    element('p','Each grain connects to one frame and one optional list. You’ll see a preview before Jot sync starts.'))
}
async function begin() {
  const {url} = await act('begin')
  root.replaceChildren()
  const s = block()
  s.append(element('span','Connect account','eyebrow'),element('h2','Sign in on Skylight'),
    element('p','Open Skylight in a new tab and sign in, including any verification code. After you reach the welcome page, copy its full address and return here.'))
  const link = element('a','Open Skylight ↗','primary')
  link.href=url
  link.target='_blank'
  link.rel='noopener noreferrer'
  actions(s,link)
  const label = element('label','Welcome page address')
  const input = element('input')
  input.type='password'
  input.placeholder='https://ourskylight.com/welcome?…'
  input.autocomplete='off'
  label.append(input)
  s.append(label,element('small','This address contains a one-time code. Keep it private. Finish within 10 minutes.'))
  actions(s,button('Finish sign-in',async()=>{
    const url=input.value.trim()
    if (!url) throw new Error('Paste the welcome page address.')
    input.value=''
    await apply('finish',{url})
  },'primary'),button('Start over',begin),button('Cancel',refresh))
}

async function picker(s, action, title, select) {
  let choices
  try { choices=(await act(action)).choices }
  catch (e) {
    actions(s,button('Try again',refresh))
    throw e
  }
  if (!choices.length) {
    s.append(element('p',action==='targets' ?
      'In Darude, open Access → Connect grains. Choose this bridge as the receiver and Jot as the service. Grant edit access, then refresh.' :
      'No choices found. Check the connected account.','notice'))
    actions(s,button('Refresh',refresh))
    return
  }
  const label=element('label',title)
  const field=element('select')
  for (const {id,name} of choices) field.add(new Option(name+' · '+id.slice(-6),id))
  label.append(field)
  s.append(label)
  actions(s,button(action==='targets'?'Preview sync':'Use this '+title.toLowerCase(),()=>select(field.value),'primary'),
    button('Refresh',refresh))
}
async function preview(id) {
  const v=await act('preview',{id})
  const s=$('#pair')
  s.replaceChildren(element('span','Sync preview','eyebrow'),element('h2',v.name))
  const stats=element('div','','stats')
  for (const [title,n] of [['To Jot',v.intoJot],['To Skylight',v.intoSky],['Matched',v.matches]]) {
    const tile=element('div')
    tile.append(element('strong',n),element('small',title))
    stats.append(tile)
  }
  s.append(stats,element('p','Sync includes active and checked items. Jot sections and sub-items appear as flat rows on Skylight. New items from the frame go to the ungrouped list.'))
  if (v.issues) s.append(element('p',v.issues===1?'One item needs review. It will wait for you.':v.issues+' items need review. Those rows will wait for you.','notice'))
  s.append(element('p','Anyone who can edit either list can change the other through sync. Deletions always need your approval.'))
  actions(s,button('Start two-way sync',()=>apply('connect',{id,code:v.code}),'primary'),button('Back',refresh))
}
function connected(link) {
  const s=block()
  s.append(element('span',link.enabled?'Two-way sync':'Sync paused','eyebrow'),element('h2',link.name))
  line(s,'Linked items',link.linked)
  line(s,'Last check',link.last ? new Date(link.last*1000).toLocaleString() : 'Waiting for first pass')
  s.append(element('p',link.enabled?'Checks for changes every two minutes while this grain runs.':'No background changes. Sync now runs a single pass.'))
  actions(s,button('Sync now',()=>apply('run'),'primary'),
    button(link.enabled?'Pause':'Resume',()=>apply('automatic',{enabled:!link.enabled})),
    button('Unpair',async()=>{
      if (confirm('Forget item links and stop syncing? Both lists will keep their current contents.')) await apply('unpair')
    }))
  if (link.pending && !link.issues.length) s.append(element('p','An add may have been interrupted. Sync now to check its outcome.','notice'))
  if (!link.issues.length) return
  const review=block()
  review.append(element('h2','Needs review · '+link.issues.length))
  const describe=r=>!r?'Removed':r.text+(r.checked?' · Checked':' · Open')
  for (const issue of link.issues) {
    const row=element('div','','issue')
    row.append(element('h3',issue.message))
    if (issue.jot || issue.choices.length) line(row,'Jot',describe(issue.jot))
    if (issue.sky || issue.choices.length) line(row,'Skylight',describe(issue.sky))
    if (issue.choices.length) actions(row,...issue.choices.map(choice=>button(choice,()=>{
      if (choice==='Delete remaining' && !confirm('Permanently delete the remaining copy of this item?')) return
      return apply('resolve',{decision:{key:issue.key,choice}})
    },choice==='Delete remaining'?'danger':'')))
    review.append(row)
  }
}

async function show(data) {
  root.replaceChildren()
  refreshing=false
  message(data.error)
  if (!data.owner) {
    status('Shared')
    const view=block()
    if (data.canRead) {
      const list=await request('items')
      view.append(element('h2',list.name))
      for (const r of Object.values(list.items)) line(view,r.checked?'Checked':'Open',r.text)
    } else view.append(element('h2','Connected service'),element('p','Use this grant through Darude tools. Only the owner can configure the bridge.'))
    return
  }
  if (!data.connected) {
    status('Not connected')
    welcome()
    return
  }
  status(data.error?'Check connection':data.link?.enabled?'Sync on':'Connected',!data.error)
  const frame=block()
  const footer=element('footer')
  footer.append(element('small','Unofficial Skylight integration'),button('Disconnect',async()=>{
    if (confirm('Remove the saved Skylight credentials and pause sync? The original frame and list stay pinned.')) await apply('disconnect')
  },'danger'))
  try {
    if (!data.frame) {
      frame.append(element('h2','Choose a frame'),element('p','This grain stays bound to the selected frame. Use another grain for a different household.'))
      return await picker(frame,'frames','Frame',id=>apply('selectFrame',{id}))
    }
    frame.append(element('span','Skylight frame','eyebrow'),element('h2',data.frame.name))
    if (!data.list) {
      frame.append(element('p','Frame tools are ready. Optionally pin one shopping or to-do list for list access and Jot sync. This choice is permanent for this grain.'))
      return await picker(frame,'lists','List',id=>apply('selectList',{id}))
    }
    line(frame,'Skylight list',data.list.name)
    if (data.link) {
      connected(data.link)
      refreshing=true
    } else {
      const s=block()
      s.id='pair'
      s.append(element('h2','Connect a Jot checklist'),element('p','Match items, sync new purchases and share checkmarks in both directions.'))
      await picker(s,'targets','Jot grain',preview)
    }
  } finally {root.append(footer)}
}
const refresh=async()=>show(await request('status'))
task(refresh)
setInterval(async()=>{
  if (!refreshing || busy || document.hidden || document.activeElement!==document.body) return
  try {
    const data=await request('status')
    if (refreshing && !busy && document.activeElement===document.body) await show(data)
  } catch {message('Could not reach the bridge. Reload to reconnect.')}
},30000)
