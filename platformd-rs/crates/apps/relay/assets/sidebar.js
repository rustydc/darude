'use strict'
const sidebar = (()=>{
  const nav=$('nav'), body=document.body
  const open=()=>body.classList.contains('drawer')
  let swipe, offlineLayout, showArchive=false

  // Chromium can treat the end of a fast drag as a fling, eating the
  // next tap. Cancel native movement only for a gesture we accepted.
  function preventFling(e) {
    if (swipe?.drag && e.cancelable) e.preventDefault()
  }
  function resetSwipe() {
    swipe=null
    document.removeEventListener('touchmove',preventFling)
  }
  function drawer(visible) {
    resetSwipe()
    body.classList.remove('swiping')
    nav.style.removeProperty('transform')
    $('#scrim').style.removeProperty('opacity')
    body.classList.toggle('drawer',visible)
    $('main').inert=panel.inert=visible
    if (visible) {
      closePopup()
      $('.search').focus({preventScroll:true})
    }
  }
  mobile.addEventListener('change',()=>drawer(false))

  // Wait for horizontal intent before capturing. Keep normal tap, vertical
  // scroll, system back, selection and pinch gestures available.
  document.addEventListener('pointerdown',e=>{
    if (swipe && !e.isPrimary) return drawer(open())
    if (!mobile.matches || !state || modal.open || e.pointerType!=='touch' || !e.isPrimary ||
        body.classList.contains('locked') || !popup.hidden || window.getSelection()?.toString()) return
    if (open() ? !e.target.closest('nav,#scrim') :
        e.clientX>64 || !e.target.closest('#bar,#feed,aside header,#detail')) return
    document.addEventListener('touchmove',preventFling,{passive:false})
    swipe={id:e.pointerId, x:e.clientX, y:e.clientY, start:e.timeStamp, closing:open()}
  })
  document.addEventListener('pointermove',e=>{
    const s=swipe
    if (s?.id!==e.pointerId) return
    const dx=(e.clientX-s.x)*(s.closing?-1:1), dy=Math.abs(e.clientY-s.y)
    if (!s.drag) {
      if (Math.max(Math.abs(dx),dy)<9) return
      if (dx<dy*1.35 || dx<=0) return resetSwipe()
      s.drag=true
      s.width=nav.offsetWidth
      body.setPointerCapture(s.id)
      body.classList.add('swiping')
    }
    const offset=Math.max(0,Math.min(s.width,s.closing?s.width-dx:dx))
    nav.style.transform=`translateX(${offset-s.width}px)`
    $('#scrim').style.opacity=offset/s.width
  })
  function finish(e) {
    const s=swipe
    if (s?.id!==e.pointerId || (e.type==='lostpointercapture' && e.target!==body)) return
    if (!s.drag) return resetSwipe()
    const distance=(e.clientX-s.x)*(s.closing?-1:1)
    const commit=e.type==='pointerup' && (distance>s.width*.34 ||
      (distance>38 && distance/(e.timeStamp-s.start)>.45))
    drawer(commit!==s.closing)
    if (!open()) read()
  }
  for (const event of ['pointerup','pointercancel','lostpointercapture']) document.addEventListener(event,finish)

  function layout() {
    if (connected) offlineLayout=null
    else if (offlineLayout && offlineLayout.account===syncKey) return offlineLayout.layout
    return state.sidebar || {revision:0,sections:[
      {name:'',rooms:state.rooms.filter(r=>!isDM(r)).map(r=>r.id)}
    ]}
  }
  function list(entry) {
    const rooms=new Map(state.rooms.map(r=>[r.id,r]))
    const sections=layout().sections
    return sections.map((section,i)=>{
      const rows=section.rooms.map(id=>rooms.get(id)).filter(r=>r&&!r.archived)
      const unread=section.collapsed?rows.reduce((n,r)=>n+(r.id===room?0:r.unread),0):0
      const tools=section.name?'':btn('organize','organize','Organize channels')+(state.edit?btn('channel','plus','New channel'):'')
      return `<div class="section"><button class="fold" data-act="fold" data-id="${i}" aria-expanded="${!section.collapsed}">
        ${icon(section.collapsed?'right':'down',14)}<span>${esc(section.name||'Channels')}</span>${unread?`<em>${unread}</em>`:''}
        </button>${tools}</div>`+rows.filter(r=>!section.collapsed||r.id===room).map(entry).join('')
    }).join('')
  }
  function archived(entry) {
    const archived=state.rooms.filter(r=>r.archived)
    if (!archived.length) return ''
    return `<div class="section"><button class="fold" data-act="archives" aria-expanded="${showArchive}">
      ${icon(showArchive?'down':'right',14)}${icon('archive',15)} Archived · ${archived.length}</button></div>`+
      archived.filter(r=>showArchive||r.id===room).map(entry).join('')
  }
  function archives() {
    showArchive=!showArchive
    navigation()
  }
  async function fold(index) {
    const next=structuredClone(layout())
    const group=next.sections[index]
    group.collapsed=!group.collapsed
    if (connected) {
      await api('sidebar',{layout:next})
      refresh()
    } else {
      offlineLayout={account:syncKey,layout:next}
      navigation()
    }
  }

  // The editor owns a draft DOM until Save. Live feed updates may replace
  // the sidebar but must never overwrite in-progress ordering or names.
  function tool(action,symbol,title) {
    return `<button type="button" class="icon" data-move="${action}" aria-label="${esc(title)}" title="${esc(title)}">${icon(symbol,17)}</button>`
  }
  function section(s,custom) {
    const header=custom?`<input aria-label="Section name" maxlength="40" placeholder="Section name" value="${esc(s.name)}" required>
      ${tool('earlier','up','Move section up')}${tool('later','down','Move section down')}${tool('remove','trash','Remove section and keep channels')}`:
      `<b>${icon('hash',16)} Channels</b>`
    return `<div class="bucket" data-collapsed="${!!s.collapsed}">
      <div class="bucket-title">${header}</div><div class="placements">${s.rooms.map(id=>{
        const r=channel(id)
        if (!r) return ''
        if (r.archived) return `<div hidden data-room="${id}"></div>`
        return `<div class="placement" data-room="${id}">
          <span class="grip" title="Drag to move">${icon('grip')}</span>${icon(roomIcon(r),16)}<span class="channel-name">${esc(r.name)}</span>
          ${tool('up','up','Move '+label(r)+' up')}${tool('down','down','Move '+label(r)+' down')}
        </div>`
      }).join('')}</div></div>`
  }
  function organize() {
    const {revision,sections}=layout()
    form('Organize channels','sidebar',`<p>Only you see this layout. Drag channels or use the arrows to move them between sections.</p>
      <button type="button" autofocus class="add-section" data-move="add">${icon('plus',16)} New section</button>
      <div class="buckets" data-revision="${revision}">${sections.map(s=>section(s,!!s.name)).join('')}</div>`,'Save layout')
    const list=$('.buckets',modal)
    const add=$('.add-section',modal)
    function update() {
      const groups=$$('.bucket',list)
      add.disabled=groups.length>50
      for (const [i,group] of groups.entries()) {
        const up=$('[data-move=earlier]',group)
        if (up) {
          up.disabled=!i
          $('[data-move=later]',group).disabled=i===groups.length-2
        }
        const rows=$$('.placement',group)
        for (const [j,row] of rows.entries()) {
          $('[data-move=up]',row).disabled=!i&&!j
          $('[data-move=down]',row).disabled=i===groups.length-1&&j===rows.length-1
        }
      }
    }
    update()
    list.parentElement.addEventListener('click',e=>{
      const button=e.target.closest('[data-move]')
      if (!button) return
      const op=button.dataset.move
      const group=button.closest('.bucket')
      const row=button.closest('.placement')
      if (op==='add') {
        list.insertAdjacentHTML('afterbegin',section({rooms:[],name:''},true))
        $('input',list).focus()
      } else if (op==='remove') {
        $('.placements',list.lastElementChild).append(...$$('[data-room]',group))
        group.remove()
        add.focus()
      } else if (op==='earlier') group.previousElementSibling.before(group)
      else if (op==='later') group.nextElementSibling.after(group)
      else {
        const rows=$$('.placement',group), i=rows.indexOf(row)
        if (op==='up') {
          if (i) rows[i-1].before(row)
          else $('.placements',group.previousElementSibling).append(row)
        } else if (rows[i+1]) rows[i+1].after(row)
        else $('.placements',group.nextElementSibling).prepend(row)
      }
      update()
      if (group?.isConnected) {
        const item=row||group
        const focus=button.disabled?$('button:enabled',item):button
        focus?.focus({preventScroll:true})
        item.scrollIntoView({block:'nearest'})
      }
    })
    reorder(list,update)
  }
  function draft(form) {
    const sections=$$('.bucket',form).map(group=>({
      name:$('input',group)?.value||'',collapsed:group.dataset.collapsed==='true',
      rooms:$$('[data-room]',group).map(el=>Number(el.dataset.room))
    }))
    return {revision:Number($('.buckets',form).dataset.revision),sections}
  }

  // Pointer capture stays on the scroll container as rows move between lists.
  function reorder(list,update) {
    let drag
    list.addEventListener('touchmove',e=>{
      if (drag && e.cancelable) e.preventDefault()
    },{passive:false})
    list.addEventListener('pointerdown',e=>{
      const grip=e.target.closest('.grip')
      if (!grip || !e.isPrimary || e.button!==0 || drag) return
      e.preventDefault()
      list.setPointerCapture(e.pointerId)
      const row=grip.parentElement
      drag={id:e.pointerId,row,origin:row.parentElement,next:row.nextSibling}
      row.classList.add('moving')
    })
    // Keep scrolling while a finger is held at the edge of a long list.
    function place() {
      const box=list.getBoundingClientRect()
      const speed=drag.y<box.top+30?-8:drag.y>box.bottom-30?8:0
      const top=list.scrollTop
      list.scrollTop+=speed
      if (list.scrollTop!==top) drag.frame=requestAnimationFrame(place)
      const y=Math.max(box.top+4,Math.min(drag.y,box.bottom-4))
      const group=document.elementFromPoint(drag.x,y)?.closest('.bucket')
      if (!group) return
      const before=$$('.placement',group).find(row=>{
        const b=row.getBoundingClientRect()
        return y<b.top+b.height/2
      })||null
      if (before!==drag.row && (before!==drag.row.nextElementSibling || group!==drag.row.closest('.bucket'))) {
        $('.placements',group).insertBefore(drag.row,before)
      }
    }
    list.addEventListener('pointermove',e=>{
      if (drag?.id!==e.pointerId) return
      drag.x=e.clientX
      drag.y=e.clientY
      cancelAnimationFrame(drag.frame)
      place()
    })
    function end(e) {
      if (drag?.id!==e.pointerId || (e.type==='lostpointercapture' && e.target!==list)) return
      cancelAnimationFrame(drag.frame)
      if (e.type!=='pointerup') drag.origin.insertBefore(drag.row,drag.next)
      drag.row.classList.remove('moving')
      drag=null
      update()
    }
    for (const event of ['pointerup','pointercancel','lostpointercapture']) list.addEventListener(event,end)
  }
  return {drawer,open,list,archived,archives,fold,organize,draft}
})()
