const $ = selector => document.querySelector(selector)
const screen = $('#screen')
let state, busy = false, pollTimer
const services = [
  ['calendar', 'Calendar', 'Read events and changes', 'Create, edit and delete events'],
  ['drive', 'Drive', 'List and download files', 'Upload new files'],
  ['sheets', 'Sheets', 'Read cells', 'Write and append rows']
]

function el(tag, text = '', cls = '') {
  const node = document.createElement(tag)
  node.textContent = text
  node.className = cls
  return node
}
function card(...nodes) {
  const s = el('section')
  s.append(...nodes)
  screen.append(s)
  return s
}
function link(text, href) {
  const a = el('a', text)
  a.href = href
  a.target = '_blank'
  a.rel = 'noopener noreferrer'
  return a
}
function button(text, click, cls = '') {
  const b = el('button', text, cls)
  b.type = 'button'
  b.onclick = () => run(click)
  return b
}
function row(...nodes) {
  const wrap = el('div', '', 'actions')
  wrap.append(...nodes)
  return wrap
}
function input(title, placeholder, type = 'text') {
  const field = el('input')
  field.type = type
  field.placeholder = placeholder
  field.autocomplete = 'off'
  const label = el('label', title)
  label.append(field)
  return [label, field]
}
function showError(message = '') {
  $('#error').textContent = message
  $('#error').hidden = !message
}
async function run(fn) {
  if (busy) return
  screen.inert = busy = true
  $('#busy').hidden = false
  showError()
  try { await fn() }
  catch (e) {
    showError(e.message)
    if (!screen.childElementCount) screen.append(button('Try again', refresh))
    $('#error').scrollIntoView({block:'nearest'})
  } finally {
    screen.inert = busy = false
    $('#busy').hidden = true
  }
}
async function post(path, body = {}) {
  const res = await fetch('./' + path, {method:'POST', headers:{
    'Content-Type':'application/json', 'X-OAuth-Flow':'1'
  }, body:JSON.stringify(body)})
  const data = await res.json().catch(() => ({}))
  if (!res.ok) throw new Error(data.error || 'Could not reach the bridge. Reopen it in Darude.')
  return data
}
function header(title, sub) {
  screen.replaceChildren(el('h1',title), el('p',sub,'intro'))
}
function serviceName(id,name) {
  const heading = el('h2',name)
  heading.prepend(el('span', id === 'calendar' ? '31' : id === 'drive' ? '△' : '▦', 'icon ' + id))
  return heading
}
function setup() {
  header(state.connected ? 'Change Google access' : state.account ? 'Reconnect ' + state.account : 'Connect a Google account',
    'Choose the services this grain can use. After sign-in, select one resource per service and share access in Darude.')
  const [clientLabel,client] = input('Client ID','…apps.googleusercontent.com')
  const [secretLabel,secret] = input('Client secret',state.connected ? 'Leave blank to reuse the saved secret' : 'Enter client secret','password')
  client.value = state.client || ''
  const consoleLink = link('Google Cloud Console','https://console.cloud.google.com/auth/clients')
  const instructions = el('p')
  instructions.append('Enable the APIs you need. In ',consoleLink,', create a Web application OAuth client. Add this exact authorized redirect URI.')
  const copy = button('Copy', async () => {
    await navigator.clipboard.writeText(state.redirect)
    copy.textContent = 'Copied'
  })
  const address = el('code')
  address.append(state.redirect.slice(0,-15),el('wbr'),'/oauth/callback')
  const url = row(address,copy)
  url.classList.add('uri')
  card(el('h2','OAuth client'), instructions, url, clientLabel, secretLabel)
  const choices = {}
  const access = card(el('h2','Google permissions'))
  const note = el('p','Drive uploads require full Drive consent from Google. Darude grants still cover only files directly inside your chosen folder.','note')
  for (const [id, title, read, write] of services) {
    const item = el('div','','service')
    const desc = el('div')
    const text = el('small')
    desc.append(serviceName(id,title),text)
    const select = el('select')
    select.setAttribute('aria-label',title + ' permissions')
    select.add(new Option('Off','off'))
    select.add(new Option('Read','read'))
    select.add(new Option('Read & write','write'))
    select.value = state.connected ? state.modes[id] : id === 'calendar' ? 'read' : 'off'
    select.onchange = () => {
      text.textContent = select.value === 'write' ? read + ' · ' + write : read
      if (id === 'drive') note.hidden = select.value !== 'write'
    }
    select.onchange()
    choices[id] = select
    item.append(desc,select)
    access.append(item)
  }
  access.append(note,el('small','Google scopes apply to your account. The grain keeps the client secret and refresh token in its private state.'))
  const actions = row(button('Continue to Google',async () => {
    const modes = Object.fromEntries(services.map(([id]) => [id,choices[id].value]))
    const result = await post('_oauth/begin',{client_id:client.value,secret:secret.value,modes})
    secret.value = ''
    waiting(result.url)
  },'primary'))
  if (state.connected) actions.append(button('Cancel',dashboard))
  access.append(actions)
}
function waiting(url) {
  header('Finish signing in', 'Open Google in a new tab. Return here after Darude receives the response.')
  const a = link('Sign in with Google', url)
  a.className = 'primary'
  const s = card(el('h2','Waiting for Google'),el('p','For your security, this link expires in 10 minutes.'))
  const stop = () => clearInterval(pollTimer)
  const check = async () => {
    try {
      const data = await post('_oauth/poll')
      if (data.waiting) return
      stop()
      await refresh()
    } catch (err) {stop(); setup(); throw err}
  }
  s.append(row(a,button('Check now',check),button('Cancel',async () => {
    stop()
    await post('action',{action:'cancel'})
    setup()
  })))
  pollTimer = setInterval(() => {if (!document.hidden && !busy) run(check)},2500)
}
async function choose(box,id) {
  const service = id === 'drive' ? 'folder' : id === 'sheets' ? 'spreadsheet' : 'calendar'
  let field, label
  if (id === 'calendar') {
    const options = await post('action',{action:'calendars'})
    if (!options.length) throw new Error('No readable calendars found.')
    label = el('label','Calendar')
    field = el('select')
    for (const c of options) field.add(new Option(c.summary + ' · ' + c.accessRole + ' · ' + c.id, c.id))
    label.append(field)
  } else {
    const pair = input(id === 'drive' ? 'Drive folder link or ID' : 'Spreadsheet link or ID','Paste a link or ID')
    label = pair[0]
    field = pair[1]
  }
  const bind = async () => {
    const value = field.value.trim()
    const match = value.match(id === 'drive' ? /\/folders\/([a-zA-Z0-9_-]+)/ : /\/spreadsheets\/d\/([a-zA-Z0-9_-]+)/)
    const resource = match ? match[1] : value
    if (!resource) throw new Error('Select a ' + service + '.')
    if (!confirm('Permanently bind this ' + service + ' to the grain? Existing grants for this service will gain access.')) return
    await post('action',{action:'pin',service:id,id:resource})
    await refresh()
  }
  box.replaceChildren(label,el('small','This selection is permanent. Use another grain for a different ' + service + '.'),row(button('Bind ' + service,bind,'primary'),button('Cancel',dashboard)))
  field.focus()
}
function dashboard() {
  header('Connected resources',state.account)
  for (const [id,title] of services) {
    const mode = state.modes[id]
    const bound = state[id]
    const box = card(serviceName(id,title))
    const status = el('span',mode === 'write' ? 'Read & write' : mode === 'read' ? 'Read only' : 'Off','mode')
    box.firstChild.append(status)
    if (bound) box.append(el('strong',bound.name,'resource'),el('small',bound.id))
    else if (mode !== 'off') {
      const picker = el('div')
      picker.append(button('Choose ' + ({calendar:'calendar',drive:'folder',sheets:'spreadsheet'})[id],() => choose(picker,id)))
      box.append(picker)
    }
    if (mode !== 'off') box.append(el('code','google.'+id+'.v1'))
  }
  card(el('h2','Share a service'),el('p','In Darude, use Access → Connect grains. Select the receiving grain and one Google interface. Keep only the permissions it needs.'))
  screen.append(row(button('Change access',setup),button('Disconnect',async () => {
    if (!confirm('Remove local credentials? Resources and the Google account stay pinned. To revoke Google consent, also remove access in your Google account.')) return
    await post('action',{action:'disconnect'})
    await refresh()
  },'danger')))
}
async function refresh() {
  state = await post('_oauth/config')
  $('#status').textContent = state.connected ? 'Connected' : 'Setup'
  $('#status').classList.toggle('live',state.connected)
  if (state.connected) dashboard()
  else setup()
}
run(refresh)
