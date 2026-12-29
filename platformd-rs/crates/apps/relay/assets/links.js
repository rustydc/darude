'use strict'
// Derive the player from an allowlisted provider and ID. Keep third-party
// scripts inside sandboxed frames, never in the Relay document.
const linkCards = (()=>{
  function seconds(raw) {
    if (/^\d+$/.test(raw)) return Number(raw)
    if (/^\d+:[0-5]\d(?::[0-5]\d)?$/.test(raw)) return raw.split(':').reduce((s,n)=>s*60+Number(n),0)
    const parts = /^(\d+h)?(\d+m)?(\d+s)?$/.exec(raw)
    if (!parts) return 0
    return (parseInt(parts[1])||0)*3600+(parseInt(parts[2])||0)*60+(parseInt(parts[3])||0)
  }
  function player(url) {
    const {hostname,pathname,searchParams} = url
    if (url.protocol!=='https:' || url.port || url.username || url.password) return
    if (/^(?:(?:www|mobile)\.)?(?:x|twitter)\.com$/.test(hostname)) {
      const post = /^\/(?:[\w]{1,15}|i\/web)\/status(?:es)?\/(\d{1,20})(?:\/(?:video|photo)\/\d+)?\/?$/.exec(pathname)
      if (!post) return
      const theme = document.body.classList.contains('dark')?'dark':'light'
      return {name:'X',type:'post',
        src:`https://platform.twitter.com/embed/Tweet.html?id=${post[1]}&dnt=true&hideThread=true&lang=en&theme=${theme}`}
    }
    let id
    if (/^(?:www\.)?youtu\.be$/.test(hostname)) {
      id = /^\/([\w-]+)\/?$/.exec(pathname)?.[1]
    } else if (/^(?:(?:www|m|music)\.)?youtube\.com$|^(?:www\.)?youtube-nocookie\.com$/.test(hostname)) {
      id = pathname==='/watch' ? searchParams.get('v') : /^\/(?:embed|shorts|live)\/([\w-]+)\/?$/.exec(pathname)?.[1]
    }
    if (!/^[\w-]{11}$/.test(id)) return
    const hash = new URLSearchParams(url.hash.slice(1))
    const start = seconds(searchParams.get('t')||searchParams.get('start')||hash.get('t')||hash.get('start')||'')
    const time = start>0 && start<1e7 ? '&start='+start : ''
    const parts = [Math.floor(start/60)%60, start%60]
    if (start>=3600) parts.unshift(Math.floor(start/3600))
    const clock = parts.map((n,i)=>String(n).padStart(i?2:1,'0')).join(':')
    return {name:'YouTube',time:time?clock:'',type:'video',
      src:`https://www.youtube-nocookie.com/embed/${id}?playsinline=1${time}`}
  }
  function embed(m,media) {
    const label = 'Open on '+media.name+(media.time?' · Starts at '+media.time:'')
    return `<div class="media-embed ${media.type}">
      <iframe class="link-player" data-id="${m.id}" loading="lazy" src="${esc(media.src)}"
        title="${media.name} ${media.type}${media.time?' starting at '+media.time:''}" referrerpolicy="origin"
        sandbox="allow-scripts allow-same-origin allow-presentation allow-popups allow-popups-to-escape-sandbox"
        allow="encrypted-media; fullscreen; picture-in-picture"></iframe>
      <a class="player-source" href="${esc(m.link)}" target="_blank" rel="noopener noreferrer">
        <span>${label}</span>${m.linkTitle?`<b dir="auto">${esc(m.linkTitle)}</b>`:''}${icon('external',14)}
      </a>
    </div>`
  }
  function card(m) {
    if (!m.link || m.deleted) return ''
    const url = new URL(m.link)
    const media = player(url)
    if (media && connected) return embed(m,media)
    if (!m.linkTitle) return ''
    const thumb = m.thumbnail && connected ? `<span class="link-art"><img src="./previews/${m.thumbnail}" alt="" loading="lazy"></span>` : ''
    const more = m.linkDescription && m.linkDescription!==m.linkTitle ? `<span>${esc(m.linkDescription)}</span>` : ''
    return `<a class="link-card" href="${esc(url.href)}" target="_blank" rel="noopener noreferrer">
      ${thumb}<span class="link-copy"><small>${esc(url.hostname)}</small><b dir="auto">${esc(m.linkTitle)}</b>${more}</span></a>`
  }

  // Detaching even an ancestor of a playing iframe restarts playback. Keep
  // the paths to unchanged frames in place while updating their siblings.
  // Feed and thread messages are always in chronological order.
  function paintMessages(root,html) {
    if (root._html===html) return
    const frames = $$('.link-player',root)
    if (!frames.length) return paint(root,html)
    const template = document.createElement('template')
    template.innerHTML = html
    const current = new Map(frames.map(frame=>[frame.dataset.id,frame]))
    const keep = new Map()
    for (let fresh of $$('.link-player',template.content)) {
      let live = current.get(fresh.dataset.id)
      if (!live || live.getAttribute('src')!==fresh.getAttribute('src')) continue
      while (live!==root) {
        keep.set(fresh,live)
        fresh = fresh.parentNode
        live = live.parentNode
      }
    }
    const retained = new Set(keep.values())
    function update(parent,source) {
      for (const node of [...parent.childNodes]) if (!retained.has(node)) node.remove()
      let cursor = parent.firstChild
      for (const node of [...source.childNodes]) {
        const live = keep.get(node)
        if (!live) {
          parent.insertBefore(node,cursor)
          continue
        }
        if (live.tagName!=='IFRAME') {
          live.className = node.className
          update(live,node)
        }
        cursor = live.nextSibling
      }
    }
    update(root,template.content)
    root._html = html
  }

  // X posts vary in height. Accept resize notices only from the exact
  // embedded window and keep the original link usable without a notice.
  window.addEventListener('message', event=>{
    if (event.origin!=='https://platform.twitter.com') return
    const message = event.data?.['twttr.embed']
    if (message?.method!=='twttr.private.resize') return
    const height = Number(message.params?.[0]?.height)
    if (!Number.isFinite(height) || height<=0) return
    const frame = $$('.media-embed.post iframe').find(el=>el.contentWindow===event.source)
    if (!frame) return
    const view = frame.closest('.scroll')
    const stick = bottom(view)
    frame.style.height = Math.max(120,Math.min(1200,Math.ceil(height)))+'px'
    if (stick) view.scrollTop = view.scrollHeight
  })
  function actions(m) {
    if (!m.link || !state.edit || m.author!==me) return ''
    if (m.linkTitle) return line('removePreview','x','Remove link preview',m.id)
    return state.linkPreviews ? line('preview','external','Add link preview',m.id) : ''
  }
  function confirm(m) {
    form('Add link preview?', 'preview',
      `<input type="hidden" name="id" value="${m.id}"><input type="hidden" name="link" value="${esc(m.link)}">
       <p>Relay will request this URL from <b>${esc(new URL(m.link).hostname)}</b> and may follow redirects and fetch an image from another site. Everyone in this conversation will see the preview.</p>`,
      'Add preview')
  }
  return {card,paintMessages,actions,confirm}
})()
