'use strict'
// One short-lived call per tab. Keep both direct and forwarded media
// outside the chat renderer and offline outbox.
const calls = (() => {
  const stage=$('#call'), dock=$('#call-dock'), back=$('[data-act=room]',dock)
  back.insertAdjacentHTML('beforeend',icon('right',16))
  // Wire order shared with calls/media.rs. Keep display tracks local
  // until Relay confirms the presenting session.
  const slots=['audio','video','screen','screenAudio']
  const mediaKind=slot=>slot==='audio'||slot==='screenAudio'?'audio':'video'
  let active = null
  Object.assign(strokes,{
    speaker:'M3 9h4l5-4v14l-5-4H3ZM16 9q3 3 0 6m3-9q6 6 0 12',
    silent:'M3 9h4l5-4v14l-5-4H3Zm13 0 6 6m0-6-6 6',
    camera:'M3 5h11q2 0 2 2v10q0 2-2 2H3q-1 0-1-2V7q0-2 1-2ZM16 10l6-4v12l-6-4',
    screen:'M4 3h16a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2ZM8 21h8M12 18v3M12 14V7m-3 3 3-3 3 3',
    stopScreen:'M4 3h16a2 2 0 0 1 2 2v11a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2ZM8 21h8M12 18v3M9 8h6v5H9Z',
    mic:'M9 5a3 3 0 0 1 6 0v7a3 3 0 0 1-6 0ZM5 10v2a7 7 0 0 0 14 0v-2m-7 9v3m-3 0h6',
    hangup:'M2 14q10-9 20 0v3l-5 1-1-4q-4-2-8 0l-1 4-5-1Z',
    expand:'M9 4H4v5M15 4h5v5M4 15v5h5m11-5v5h-5',
    shrink:'M4 9h5V4m6 0v5h5m0 6h-5v5m-6 0v-5H4'
  })
  for (const key of ['mic','camera']) strokes[key+'Off']=strokes[key]+' M3 3l18 18'

  function button(r) {
    if (!state.edit || r.archived || !connected || (r.peer && person(r.peer).apiHandle)) return ''
    const count=state.calls?.[r.id], screens=state.screenShares?.[r.id]
    const title=state.callFull?'Call is full':count?`Join call · ${count} in call`+(screens?' · Screen available':''):'Start video call'
    return `<button data-act="call" title="${title}" aria-label="${title}" class="call-launch ${count?'live':''}" ${state.callFull?'disabled':''}>
      ${icon(screens?'screen':'camera',18)}${count?`<b>${count}</b>`:''}</button>`
  }

  function badge(id) {
    const count=state.calls?.[id], screens=state.screenShares?.[id]
    if (!connected || !count) return ''
    return `<b class="call-dot" title="${screens?'Screen available':'In call'}">${icon(screens?'screen':'camera',14)} ${count}</b>`
  }

  function banner() {
    const el=$('#call-banner')
    const ids=state.callParticipants
    el.hidden=!connected || !state.edit || !ids?.length || current().archived
    if (el.hidden) return paint(el,'')
    const screens=state.screenShares?.[room]
    const name=id=>esc(id===me?'You':person(id).name)
    const sharing=screens?` · ${screens===1?'Screen sharing':screens+' screens'}`:''
    const open=$('details',el)?.open
    paint(el,`<details>
        <summary>
          <span class="call-faces" aria-hidden="true">
            ${ids.slice(0,3).map(id=>faces(id,28)).join('')}
            ${ids.length>3?`<b>+${ids.length-3}</b>`:''}
          </span>
          <span class="call-info">
            <strong>${ids.length} in call${sharing}</strong>
            <span>${ids.map(name).join(', ')}</span>
          </span>
          ${icon('down',14)}
        </summary>
        <ul>${ids.map(id=>`<li>${faces(id,24)}${name(id)}</li>`).join('')}</ul>
      </details>
      ${state.callFull?'<b>Full</b>':`<button data-act="call">${icon(screens?'screen':'camera',16)}Join</button>`}`)
    if (open) $('details',el).open=true
  }

  function tile(id, local=false) {
    const el=document.createElement('div')
    el.className='call-tile'+(local?' local':'')
    el.innerHTML=`<video autoplay playsinline></video><div class="stand-in">${avatar(person(id),68)}</div>
      <span class="call-name">${icon('micOff',14)}<b>${local?'You':esc(person(id).name)}</b></span>
      <span class="call-link"></span>`
    $('.call-grid',stage).append(el)
    const video=$('video',el)
    video.muted=local
    return {el,video,id}
  }

  function show(tile, mic, camera) {
    $('.call-name svg',tile.el).style.display=mic?'none':''
    tile.el.classList.toggle('show-video',camera)
  }

  // Move only the controls. The media elements and peer connections stay
  // mounted in the original call even when browsing another conversation.
  function layout() {
    const c=active
    if (!c) return
    if (state && (!channel(c.room) || channel(c.room).archived)) return leave()
    if (!c.session) return room===c.room?controls(c):leave()
    const compact=room!==c.room || (mobile.matches && !panel.hidden)
    if (compact) {
      const anchor=mobile.matches?(panel.hidden?$('#bar'):$('header',panel)):$('.settings-link')
      if (anchor.nextElementSibling!==dock) anchor.after(dock)
    }
    if (compact===stage.hidden) return
    stage.hidden=compact
    dock.hidden=!compact
    if (compact) {
      back.dataset.id=c.room
      $('.dock-head',dock).append(c.sound)
      dock.append(c.buttons)
    } else {
      $('[data-call=size]',stage).before(c.sound)
      stage.append(c.buttons)
    }
    controls(c)
  }
  mobile.addEventListener('change',layout)

  function controls(c) {
    if (active!==c) return
    if (!state.edit || !channel(c.room)) return leave()
    for (const [kind,name,svg] of [['audio','microphone','mic'],['video','camera','camera']]) {
      const on=!!c[kind]
      const title=`Turn ${on?'off':'on'} ${name}`
      const button=$(`[data-call=${kind}]`,c.buttons)
      button.title=title
      button.setAttribute('aria-label',title)
      button.setAttribute('aria-pressed',String(on))
      button.innerHTML=icon(svg+(on?'':'Off'),20)
      button.disabled=c.pending.has(kind)
    }
    if (!c.session) {
      const join=$('[data-call=join]',c.buttons)
      join.disabled=c.pending.size>0 || c.joining || !!state.callFull
      const text=state.callFull?'Call is full':!state.calls?.[c.room]?'Start call':
        state.screenShares?.[c.room] && !c.audio && !c.video?'Join to watch':'Join call'
      if (join.textContent!==text) join.textContent=text
    }
    presentation(c)
    show(c.local, !!c.audio, !!c.video)
    const count=c.peers.size+1
    $('.call-grid',stage).dataset.count=count
    const status=count+' in call'
    $('.call-status',stage).textContent=!c.session?'Preview':status+(c.sfu?' · via Relay':'')
    if (!dock.hidden) {
      const name=label(channel(c.room))
      back.title='Return to call in '+name
      back.setAttribute('aria-label',back.title)
      if ($('b',back).textContent!==name) $('b',back).textContent=name
      const info=c.screen?'Sharing screen':status
      if ($('small',back).textContent!==info) $('small',back).textContent=info
      dock.classList.toggle('sharing',!!c.screen)
    }
  }

  function open(expectedCall) {
    if (!connected || !state.edit) return
    if (active) {
      if (active.room===room) return resize()
      return form('Switch calls?', 'switch-call',
        `<p>Leave the call in ${esc(label(channel(active.room)))} to preview a call in ${esc(label(current()))}? Your mic, camera and screen sharing will stop.</p>`,
        'Leave and preview')
    }
    if (!window.isSecureContext || !window.RTCPeerConnection) {
      return toast('Video calls require HTTPS or localhost and a browser with WebRTC.')
    }
    const c=active={room, expectedCall, peers:new Map(), pending:new Set(), out:[], localStream:new MediaStream(),
      audio:null,video:null,screen:null,sharing:false,session:null,joining:false,
      screenAudio:null,includeAudio:false,presenters:[],focus:null,views:new Map()}
    stage.hidden=false
    stage.className='preview'
    stage.innerHTML=`<div class="call-head">
      <strong aria-live="polite">${esc(label(current()))}</strong><span class="call-status" role="status"></span>
      <div class="spacer"></div><button data-call="sound" hidden>Play audio</button>
      <button data-call="size" class="icon" title="Expand call" aria-label="Expand call">${icon('expand')}</button>
      <button data-call="cancel" class="icon" title="Cancel" aria-label="Cancel">${icon('x')}</button>
      </div>
      <div class="screen-picker" role="group" aria-label="Choose a shared screen" hidden>
        <button data-call="overview">All screens</button>
      </div>
      <div class="call-body">
        <div class="call-screens" hidden></div>
        <div class="call-grid"></div>
      </div>
      <p class="call-hint">Only you can see this preview. Calls may route through Relay or connect directly and reveal your IP address to other participants.</p>
      <p class="call-hint audio-hint" role="status" hidden>Enable audio in the browser picker. System audio can include this call and other apps.</p>
      <div class="call-controls"><button data-call="audio"></button><button data-call="video"></button>
      <div class="share-controls" hidden><button data-call="screen"></button><button data-call="screenAudio"></button></div>
      <button data-call="join"></button>
      <button data-call="leave" title="Leave call" aria-label="Leave call" hidden>${icon('hangup',21)}<span>Leave</span></button></div>`
    c.buttons=$('.call-controls',stage)
    c.sound=$('[data-call=sound]',stage)
    c.local=tile(me,true)
    c.local.video.srcObject=c.localStream
    controls(c)
    $('[data-call=join]',stage).focus({preventScroll:true})
  }

  function resize() {
    const full=stage.classList.toggle('expanded')
    if (!full) active.focus=null
    const b=$('[data-call=size]',stage)
    b.title=full?'Show chat':'Expand call'
    b.setAttribute('aria-label',b.title)
    b.innerHTML=icon(full?'shrink':'expand')
    presentation(active)
  }

  function screenView(c,session) {
    const panel=document.createElement('div')
    panel.className='shared-screen'
    panel.innerHTML=`<button data-call="focus"><span><b></b>${icon('expand',14)}</span><video autoplay playsinline muted></video></button>
      <div class="screen-mix" hidden><audio></audio><button data-call="muteScreen"></button>
      <input type="range" min="0" max="100" value="100"></div>`
    const tile=$('button',panel)
    tile.dataset.session=session
    $('.call-screens',stage).append(panel)
    const tab=document.createElement('button')
    tab.dataset.call='switch'
    tab.dataset.session=session
    $('.screen-picker',stage).append(tab)
    const view={panel,tile,tab,video:$('video',tile),mix:$('.screen-mix',panel),
      audio:$('audio',panel),mute:$('[data-call=muteScreen]',panel),volume:$('input',panel),muted:false}
    view.mute.onclick=()=>{
      view.muted=!view.muted
      if (!view.muted && !view.volume.valueAsNumber) view.volume.value=100
      mixScreen(view)
    }
    view.volume.oninput=()=>{
      view.muted=!view.volume.valueAsNumber
      mixScreen(view)
    }
    c.views.set(session,view)
    return view
  }

  function mixScreen({panel,tab,audio,mute,volume,muted}) {
    audio.volume=volume.valueAsNumber/100
    audio.muted=panel.hidden || muted
    mute.title=(muted?'Unmute ':'Mute ')+tab.textContent
    mute.setAttribute('aria-label',mute.title)
    volume.setAttribute('aria-label','Volume for '+tab.textContent)
    paint(mute,icon(muted?'silent':'speaker',17))
  }

  function presentation(c) {
    const share=$('[data-call=screen]',c.buttons)
    $('.share-controls',c.buttons).hidden=!c.session || !navigator.mediaDevices?.getDisplayMedia || (stage.hidden && !c.screen)
    share.disabled=c.pending.has('screen')
    const title=c.screen?'Stop sharing':'Share screen'
    share.title=title
    share.setAttribute('aria-label',title)
    share.setAttribute('aria-pressed',String(!!c.screen))
    paint(share,icon(c.screen?'stopScreen':'screen',20)+'<span>'+title+'</span>')
    const toggleAudio=$('[data-call=screenAudio]',c.buttons)
    const on=c.screen?!!c.screenAudio?.enabled:c.includeAudio
    toggleAudio.hidden=!!c.screen && !c.screenAudio
    toggleAudio.disabled=share.disabled
    toggleAudio.title=c.screen?(on?'Mute shared audio':'Unmute shared audio'):'Include audio when sharing your screen'
    toggleAudio.setAttribute('aria-label',toggleAudio.title)
    toggleAudio.setAttribute('aria-pressed',String(on))
    const audioLabel=c.screen?(on?'Sharing audio':'Audio muted'):'Include audio'
    paint(toggleAudio,icon(on?'speaker':'silent',18)+'<span>'+audioLabel+'</span>')
    $('.audio-hint',stage).hidden=!!c.screen || !on
    // Key by call session so a roster refresh or a new media connection
    // never reshuffles the tiles or changes the viewer's selection.
    const screens=new Map()
    if (c.display) screens.set(c.session,{name:'Your screen',stream:c.display})
    for (const {session,id,screenAudio} of c.presenters) {
      const peer=c.peers.get(session)
      screens.set(session,{name:person(id).name+'’s screen',stream:peer?.display || null,
        sound:screenAudio?peer?.screenAudio:null})
    }
    for (const [session,view] of c.views) {
      if (screens.has(session)) continue
      view.video.srcObject=null
      view.audio.srcObject=null
      view.panel.remove()
      view.tab.remove()
      c.views.delete(session)
    }
    if (!screens.has(c.focus)) c.focus=null
    const grid=$('.call-screens',stage)
    const count=screens.size
    grid.hidden=!count
    grid.dataset.count=c.focus?1:count
    stage.classList.toggle('presenting',!!count)
    stage.classList.toggle('focused',!!c.focus)
    $('.screen-picker',stage).hidden=!c.focus || count<2
    for (const [session,{name,stream,sound}] of screens) {
      const view=c.views.get(session) || screenView(c,session)
      const {panel,tile,video,tab,mix,audio}=view
      if (video.srcObject!==stream) video.srcObject=stream
      panel.hidden=!!c.focus && session!==c.focus
      tile.title=c.focus?(count>1?'Show all screens':'Show participants'):
        session===c.session?'Focus on your screen':'Focus on '+name
      tile.setAttribute('aria-label',tile.title)
      if (tab.textContent!==name) {
        $('b',tile).textContent=name
        tab.textContent=tab.title=name
      }
      tab.setAttribute('aria-pressed',String(session===c.focus))
      mix.hidden=!sound
      if (sound) mixScreen(view)
      if (audio.srcObject!==(sound || null)) {
        audio.srcObject=sound || null
        if (sound) play(audio)
      }
    }
    const heading=$('.call-head strong',stage)
    const text=c.screen?(c.sharing?'You’re sharing':'Starting screen share…'):
      count>1?count+' shared screens':count?screens.values().next().value.name:label(channel(c.room))
    if (heading.textContent!==text) heading.textContent=text
  }

  function stopPeer(p) {
    clearTimeout(p.deadline)
    p.pc?.close()
    p.video.srcObject=null
    p.el.remove()
  }

  function leave() {
    const c=active
    if (!c) return
    active=null
    clearTimeout(c.timer)
    c.controller?.abort()
    c.screen?.stop()
    c.screenAudio?.stop()
    for (const view of c.views.values()) view.audio.srcObject=null
    for (const track of c.localStream.getTracks()) track.stop()
    resetMedia(c)
    dock.hidden=true
    c.buttons.remove()
    c.sound.remove()
    stage.hidden=true
    stage.className=''
    stage.replaceChildren()
    if (c.session) depart(c)
  }

  function depart(c) {
    // keepalive allows a navigation to hand off the final leave. A crashed
    // client will instead disappear when its presence expires.
    fetch('./api',{method:'POST',keepalive:true,headers:{'Content-Type':'application/json'},
      body:JSON.stringify({op:'call',action:'leave',room:c.room,me,syncKey,session:c.session})}).catch(()=>{})
  }

  function outgoing(c,slot) {
    if ((slot==='screen' || slot==='screenAudio') && !c.sharing) return null
    if (slot==='screenAudio' && !c.screenAudio?.enabled) return null
    return c[slot]
  }

  function replace(c,slot) {
    const track=outgoing(c,slot)
    for (const link of c.sfu?[c.sfu]:c.peers.values()) {
      link.senders[slot]?.replaceTrack(track).catch(()=>{
        if (active!==c || link.pc.signalingState==='closed' || outgoing(c,slot)!==track) return
        if (slot==='screen' && track) {
          stopScreen(c)
          toast('Unable to send your screen. Try sharing again.')
        } else if (slot==='screenAudio' && track) {
          stopScreenAudio(c)
          toast('Could not send audio. Your screen is still shared.')
        } else if (link.el) problem(link)
        else toast('Could not change media device')
      })
    }
  }

  function stopScreenAudio(c) {
    if (!c.screenAudio) return
    c.screenAudio.stop()
    c.screenAudio=null
    replace(c,'screenAudio')
    controls(c)
  }

  function stopScreen(c) {
    if (!c.screen) return
    stopScreenAudio(c)
    c.screen.stop()
    c.screen=null
    c.display=null
    c.sharing=false
    replace(c,'screen')
    controls(c)
  }

  async function shareScreen(c) {
    if (c.screen) return stopScreen(c)
    if (!c.session || c.pending.has('screen')) return
    c.pending.add('screen')
    controls(c)
    try {
      // The picker decides which sources can provide audio. Never substitute
      // the microphone for an unavailable track or replay the share locally.
      const stream=await navigator.mediaDevices.getDisplayMedia({
        video:{frameRate:{ideal:15,max:30}},selfBrowserSurface:'exclude',
        audio:c.includeAudio?{
          suppressLocalAudioPlayback:false,restrictOwnAudio:true,channelCount:2,
          echoCancellation:false,noiseSuppression:false,autoGainControl:false
        }:false,
        systemAudio:c.includeAudio?'include':'exclude',windowAudio:c.includeAudio?'window':'exclude'
      })
      const [track]=stream.getVideoTracks()
      if (active!==c || stage.hidden || !track || track.readyState==='ended') {
        for (const t of stream.getTracks()) t.stop()
        return
      }
      const sound=c.includeAudio && stream.getAudioTracks().find(t=>t.readyState==='live')
      for (const t of stream.getTracks()) if (t!==track && t!==sound) t.stop()
      if ('contentHint' in track) track.contentHint='detail'
      c.display=new MediaStream([track])
      c.screen=track
      track.onended=()=>{if (active===c && c.screen===track) stopScreen(c)}
      if (sound) {
        if ('contentHint' in sound) sound.contentHint='music'
        c.screenAudio=sound
        sound.onended=()=>{
          if (active!==c || c.screenAudio!==sound) return
          stopScreenAudio(c)
          toast('Shared audio ended. Your screen is still shared.')
        }
      } else if (c.includeAudio) toast('Sharing video only. No audio was provided by the browser.')
      c.includeAudio=false
    } catch(e) {
      if (active===c && e.name!=='AbortError') toast(e.name==='NotAllowedError'
        ? 'Screen sharing was cancelled or blocked.' : 'Could not share this screen.')
    } finally {
      c.pending.delete('screen')
      controls(c)
    }
  }

  async function toggle(c,kind) {
    if (c.pending.has(kind)) return
    c.pending.add(kind)
    controls(c)
    try {
      if (c[kind]) {
        c[kind].stop()
        c.localStream.removeTrack(c[kind])
        c[kind]=null
      } else {
        const constraints=kind==='video'
          ? {video:{width:{ideal:640},height:{ideal:360},frameRate:{ideal:20,max:30},facingMode:'user'}}
          : {audio:{echoCancellation:true,noiseSuppression:true}}
        const stream=await navigator.mediaDevices.getUserMedia(constraints)
        const [track]=stream.getTracks()
        if (active!==c) {track.stop();return}
        c[kind]=track
        track.onended=()=>{if (active===c && c[kind]===track) toggle(c,kind)}
        c.localStream.addTrack(track)
        if (kind==='video') c.local.video.play().catch(()=>{})
      }
      replace(c,kind)
    } catch {
      if (active===c) toast(`Check ${kind==='audio'?'microphone':'camera'} permissions and device availability.`)
    } finally {
      c.pending.delete(kind)
      controls(c)
    }
  }

  function problem(p) {
    $('.call-link',p.el).textContent='Unable to connect. Try rejoining or ask about a TURN server.'
  }

  function play(element) {
    element.play().catch(e=>{
      if (e.name==='NotAllowedError' && element.isConnected && active) active.sound.hidden=false
    })
  }

  function incoming(c,p,slot,track) {
    if (slot==='screen' || slot==='screenAudio') {
      if (slot==='screen') p.display=new MediaStream([track])
      else p.screenAudio=new MediaStream([track])
      if (active===c) presentation(c)
    } else {
      p.stream.addTrack(track)
      track.onunmute=()=>play(p.video)
      play(p.video)
    }
  }

  // Reserve all four tracks even for a listen-only participant.
  async function bind(c,p,t,slot) {
    t.direction='sendrecv'
    p.senders[slot]=t.sender
    await t.sender.replaceTrack(outgoing(c,slot))
  }

  async function connect(c,member) {
    const pc=new RTCPeerConnection({iceServers:c.iceServers})
    const p={...tile(member.id), pc, senders:{}, stream:new MediaStream(), waiting:[]}
    c.peers.set(member.session,p)
    p.send=(kind,data)=>{if (c.peers.get(member.session)===p) c.out.push({to:member.session,kind,data})}
    p.video.srcObject=p.stream
    const status=$('.call-link',p.el)
    status.textContent='Connecting…'
    const failed=()=>{
      if (active!==c || c.peers.get(member.session)!==p) return
      if (c.media) {c.fallback=member.session;status.textContent='Trying Relay…'}
      else problem(p)
    }
    p.deadline=setTimeout(()=>{if (pc.connectionState!=='connected') failed()},c.media?8000:18000)
    pc.onconnectionstatechange=()=>{
      if (pc.connectionState==='failed') failed()
      else if (pc.connectionState==='disconnected') status.textContent='Reconnecting…'
      else if (pc.connectionState==='connected') {
        clearTimeout(p.deadline)
        status.textContent=''
      }
    }
    pc.ontrack=({track,transceiver})=>{
      const slot=slots[pc.getTransceivers().indexOf(transceiver)]
      if (slot) incoming(c,p,slot,track)
    }
    let hasRoute=false
    pc.onicecandidate=({candidate})=>{
      if (candidate) {
        hasRoute=true
        p.send('ice',JSON.stringify(candidate))
      } else if (!hasRoute) {
        status.textContent='No media route. This network may require a TURN server.'
      }
    }
    // Stable session order gives each pair exactly one offerer.
    p.offerer=c.session<member.session
    if (p.offerer) {
      for (const slot of slots) await bind(c,p,pc.addTransceiver(mediaKind(slot)),slot)
      await pc.setLocalDescription(await pc.createOffer())
      p.send('offer',pc.localDescription.sdp)
    }
    return p
  }

  async function receive(c,p,{kind,data}) {
    const {pc}=p
    if (kind==='ice') {
      const candidate=JSON.parse(data)
      if (pc.remoteDescription) await pc.addIceCandidate(candidate)
      else if (p.waiting.length<64) p.waiting.push(candidate)
      return
    }
    if (pc.remoteDescription || kind!==(p.offerer?'answer':'offer')) return
    await pc.setRemoteDescription({type:kind,sdp:data})
    if (kind==='offer') {
      const tracks=pc.getTransceivers()
      if (tracks.length!==slots.length || tracks.some((t,i)=>t.receiver.track.kind!==mediaKind(slots[i]))) {
        return problem(p)
      }
      for (const [i,t] of tracks.entries()) await bind(c,p,t,slots[i])
      await pc.setLocalDescription(await pc.createAnswer())
      p.send('answer',pc.localDescription.sdp)
    }
    for (const candidate of p.waiting.splice(0)) await pc.addIceCandidate(candidate)
  }

  // One bundled WebRTC connection publishes the local tracks.
  // Both sides agree on receive order by session ID. A stale offer is
  // rejected by Relay if membership changed while the browser built it.
  async function connectSfu(c,peers,key) {
    const pc=new RTCPeerConnection({iceServers:c.iceServers,bundlePolicy:'max-bundle'})
    const link=c.sfu={pc,key,senders:{}}
    const targets=new Map()
    const status=text=>{
      if (c.sfu!==link) return
      for (const p of c.peers.values()) $('.call-link',p.el).textContent=text
    }
    pc.onconnectionstatechange=()=>{
      if (pc.connectionState==='connected') {
        clearTimeout(link.deadline)
        status('')
      } else if (pc.connectionState==='failed') {
        status('Media server unreachable. Check your network or TURN service.')
      } else if (pc.connectionState==='disconnected') status('Reconnecting…')
    }
    link.deadline=setTimeout(()=>{
      if (pc.connectionState!=='connected') status('Media server unreachable. Check your network or TURN service.')
    },18000)
    pc.ontrack=({track,transceiver})=>{
      const target=targets.get(transceiver)
      if (target && c.sfu===link) incoming(c,target.p,target.slot,track)
    }
    for (const slot of slots) {
      const {sender}=pc.addTransceiver(mediaKind(slot),{direction:'sendonly'})
      link.senders[slot]=sender
      await sender.replaceTrack(outgoing(c,slot))
      if (active!==c) return
    }
    for (const m of peers) {
      const p={...tile(m.id),stream:new MediaStream()}
      c.peers.set(m.session,p)
      p.video.srcObject=p.stream
      for (const slot of slots) {
        targets.set(pc.addTransceiver(mediaKind(slot),{direction:'recvonly'}),{p,slot})
      }
    }
    status('Connecting…')
    await pc.setLocalDescription(await pc.createOffer())
    if (active!==c) return
    const data=await exchange(c,'sfu',{receivers:peers.map(m=>m.session),offer:pc.localDescription.sdp})
    if (active===c) await pc.setRemoteDescription({type:'answer',sdp:data.answer})
  }

  function resetMedia(c) {
    if (c.sfu) {
      const link=c.sfu
      c.sfu=null
      clearTimeout(link.deadline)
      link.pc.close()
    }
    for (const p of c.peers.values()) stopPeer(p)
    c.peers.clear()
    c.out=[]
  }

  async function media(c,peers,signals,sfu) {
    if (sfu) {
      peers.sort((a,b)=>a.session<b.session?-1:1)
      const key=peers.map(p=>p.session).join(',')
      if (c.sfu?.key!==key) {
        resetMedia(c)
        try {
          await connectSfu(c,peers,key)
        } catch(e) {
          resetMedia(c)
          if (e.status===409) return
          throw e
        }
      }
      for (const m of peers) {
        const p=c.peers.get(m.session)
        if (p) show(p,m.mic,m.camera)
      }
      return
    }
    if (c.sfu) resetMedia(c)
    for (const [session,p] of c.peers) {
      if (!peers.some(m=>m.session===session)) {stopPeer(p);c.peers.delete(session)}
    }
    for (const m of peers) {
      if (active!==c) return
      const p=c.peers.get(m.session)||await connect(c,m)
      show(p,m.mic,m.camera)
    }
    for (const signal of signals) {
      const p=c.peers.get(signal.from)
      if (p && active===c) await receive(c,p,signal).catch(()=>problem(p))
    }
  }

  function exchange(c,action,extra={}) {
    const controller=c.controller=new AbortController()
    const timeout=setTimeout(()=>controller.abort(),6000)
    const body={action,room:c.room,session:c.session||'',mic:!!c.audio,camera:!!c.video,...extra}
    if (action==='sync') {
      body.screen=!!c.screen
      body.screenAudio=!!c.screenAudio?.enabled
      body.signals=c.out.splice(0,64)
      body.fallback=c.fallback
      c.fallback=null
    }
    return api('call',body,controller.signal).finally(()=>clearTimeout(timeout))
  }

  async function sync(c) {
    try {
      const requested=c.screen
      const data=await exchange(c,'sync')
      if (active!==c) return
      c.presenters=data.peers.filter(p=>p.screen)
      if (requested && c.screen===requested) {
        if (!data.screen) stopScreen(c)
        else if (!c.sharing) {
          c.sharing=true
          replace(c,'screen')
          if (c.screenAudio) replace(c,'screenAudio')
        }
      }
      c.media=data.media
      await media(c,data.peers,data.signals,data.sfu)
      if (active!==c) return
      controls(c)
      const connecting=c.sfu?c.sfu.pc.connectionState!=='connected':[...c.peers.values()].some(p=>p.pc.connectionState==='connecting')
      c.timer=setTimeout(()=>sync(c),c.out.length?30:connecting?300:1000)
    } catch(e) {
      if (active!==c) return
      leave()
      toast(e.status?e.message:'Lost the call connection. Rejoin to try again.')
    }
  }

  async function join(c) {
    if (c.joining || c.session) return
    c.joining=true
    controls(c)
    try {
      const data=await exchange(c,'join',{expectedCall:c.expectedCall})
      c.session=data.session
      if (active!==c) return depart(c)
      c.iceServers=data.iceServers
      stage.classList.remove('preview')
      for (const name of ['cancel','join']) $(`[data-call=${name}]`,stage).hidden=true
      $('.call-hint',stage).hidden=true
      $('[data-call=leave]',stage).hidden=false
      controls(c)
      sync(c)
    } catch(e) {
      if (active!==c) return
      leave()
      toast(e.status?e.message:'Unable to join the call. Please try again.')
    }
  }

  function click(e) {
    const c=active, {call:action,session}=e.target.closest('[data-call]')?.dataset || {}
    if (!c || !action) return
    if (action==='leave'||action==='cancel') leave()
    if (action==='size') resize()
    if (action==='focus' || action==='switch' || action==='overview') {
      if (!stage.classList.contains('expanded')) resize()
      c.focus=action==='overview' || (action==='focus' && c.focus===session)?null:session
      presentation(c)
      c.views.get(c.focus)?.tab.scrollIntoView({block:'nearest',inline:'nearest'})
    }
    if (action==='screen') shareScreen(c)
    if (action==='screenAudio') {
      if (c.screenAudio) {
        c.screenAudio.enabled=!c.screenAudio.enabled
        replace(c,'screenAudio')
      } else if (!c.screen) c.includeAudio=!c.includeAudio
      controls(c)
    }
    if (action==='audio'||action==='video') toggle(c,action)
    if (action==='join') join(c)
    if (action==='sound') {
      c.sound.hidden=true
      for (const p of c.peers.values()) play(p.video)
      for (const {audio} of c.views.values()) if (audio.srcObject) play(audio)
    }
  }
  stage.addEventListener('click',click)
  dock.addEventListener('click',click)
  window.addEventListener('pagehide',leave)
  window.addEventListener('offline',leave)
  function onKey(e) {
    if (!active || stage.hidden || modal.open || e.key!=='Escape') return false
    if (stage.classList.contains('expanded')) resize()
    else if (!active.session) leave()
    else return false
    return true
  }
  return {button,badge,banner,open,leave,layout,onKey}
})()
