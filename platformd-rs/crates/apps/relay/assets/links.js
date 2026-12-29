'use strict'
// No provider scripts or remote posters in the conversation. Derive the
// player from an allowlisted provider and ID, never from page metadata.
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
      return {name:'X',action:'View post',type:'post',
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
    return {name:'YouTube',action:time?'Play from '+clock:'Play video',type:'video',
      src:`https://www.youtube-nocookie.com/embed/${id}?autoplay=1&playsinline=1${time}`}
  }
  function card(m) {
    if (!m.link || m.deleted) return ''
    const url = new URL(m.link)
    const media = player(url)
    if (!m.linkTitle && !media) return ''
    const thumb = m.thumbnail && connected ? `<img src="./previews/${m.thumbnail}" alt="" loading="lazy">` : ''
    const visual = thumb || media ? `<span class="link-art">${thumb}${media?icon(media.type==='post'?'post':'play',22):''}</span>` : ''
    const title = m.linkTitle || media.action
    const more = m.linkDescription && m.linkDescription!==title ? `<span>${esc(m.linkDescription)}</span>` : ''
    const label = media ? media.name+(m.linkTitle?' · '+media.action:'') : url.hostname
    const content = `${visual}<span class="link-copy"><small>${esc(label)}</small><b dir="auto">${esc(title)}</b>${more}</span>`
    if (media) return `<button class="link-card ${media.type}${m.linkTitle?'':' compact-player'}" data-act="play-link" data-id="${m.id}">${content}</button>`
    return `<a class="link-card" href="${esc(url.href)}" target="_blank" rel="noopener noreferrer">${content}</a>`
  }
  function play(m) {
    if (!m?.link) return
    const media = player(new URL(m.link))
    if (!media) return
    // Keep a playing video outside the feed so live updates don't restart it.
    show(media.name, `<iframe class="link-player ${media.type}" data-id="${m.id}" data-link="${esc(m.link)}"
      src="${esc(media.src)}" title="${media.name} ${media.type}" referrerpolicy="origin"
      sandbox="allow-scripts allow-same-origin allow-presentation allow-popups allow-popups-to-escape-sandbox"
      allow="autoplay; encrypted-media; fullscreen; picture-in-picture"></iframe>
      <a class="player-source" href="${esc(m.link)}" target="_blank" rel="noopener noreferrer">Open on ${media.name} ${icon('external',15)}</a>`)
  }
  modal.addEventListener('close',()=>$('.link-player',modal)?.remove())
  function sync() {
    const frame = $('.link-player',modal)
    if (frame && byId(Number(frame.dataset.id))?.link!==frame.dataset.link) modal.close()
  }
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
  return {card,play,sync,actions,confirm}
})()
