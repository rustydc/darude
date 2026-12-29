'use strict'
// The stored message and the API both use :name:. Only the UI expands it.
const customEmoji = (() => {
  const library=new Map()
  const code = item => `:${item.name}:`
  function update() {
    library.clear()
    for (const item of state.emoji||[]) library.set(code(item),item)
  }
  function image(token) {
    const item=library.get(token.toLowerCase())
    if (!item || !connected) return esc(token)
    return `<img class="custom-emoji" src="./emoji/${item.id}" alt="${esc(token)}" title="${esc(token)}" loading="lazy">`
  }
  // Apply only to plain text fragments, never code, URLs or HTML attributes.
  function expand(text) {
    return esc(text).replace(/https?:\/\/\S+|:[a-zA-Z0-9_-]{1,30}:/g,token=>token.startsWith(':')?image(token):token)
  }
  function jumbo(text) {
    if (!connected || !/^(?::[a-zA-Z0-9_-]{1,30}:\s*){1,3}$/.test(text)) return false
    return text.toLowerCase().match(/:[a-z0-9_-]+:/g).every(token=>library.has(token))
  }
  function picker(el,id) {
    const button = token => `<button data-act="${id?'react':'insert'}" data-id="${id||0}" data-emoji="${esc(token)}" aria-label="${esc(token)}">${image(token)}</button>`
    const workspace=connected&&library.size?`<div class="emoji-title"><b>Workspace</b><button class="link" data-act="manage-emoji">Manage</button></div>
      ${library.size>12?'<input type="search" placeholder="Find custom emoji" aria-label="Find custom emoji">':''}
      <div class="emojis custom-grid">${Array.from(library.keys(),button).join('')}</div>`:''
    pop(el,`<div class="emoji-picker">${workspace}
      <div class="emoji-title"><b>Emoji</b>${connected?`<button class="link" data-act="add-emoji" data-id="${id||0}">${icon('plus',15)} Add emoji</button>`:''}</div>
      <div class="emojis">${emojis.map(button).join('')}</div></div>`)
    const search=$('input',popup)
    if (search) search.oninput=()=>{
      const query=search.value.trim().toLowerCase()
      for (const choice of $$('.custom-grid button',popup)) choice.hidden=!choice.dataset.emoji.includes(query)
    }
  }
  function manage() {
    show('Workspace emoji',`<div class="pad emoji-list">${Array.from(library.values(),item=>
      `<div class="member-line">${image(code(item))}<div><b>${esc(code(item))}</b>
        <small>Added by ${esc(person(item.creator).name)}</small></div>
        ${state.owner||item.creator===me?btn('remove-emoji','trash','Remove '+code(item),item.id):''}</div>`
    ).join('')}</div>`)
  }
  function remove(id) {
    const item=state.emoji.find(item=>item.id===id)
    if (!item) return modal.close()
    form('Remove '+code(item)+'?', 'removeEmoji',`<input name="id" type="hidden" value="${id}">
      <p>Messages will show the shortcode. Reactions using this emoji will be removed for everyone.</p>`,'Remove emoji')
  }
  function add(id) {
    form('Add custom emoji','addEmoji',`<input type="hidden" name="message" value="${id}">
      <div class="emoji-upload"><div class="emoji-sample">${icon('smile',36)}</div>
        <div><button type="button" class="link">Choose image</button><small>PNG, JPEG, WebP or GIF · Up to 2 MB</small></div>
        <input type="file" name="image" accept="image/png,image/jpeg,image/webp,image/gif" hidden>
      </div>
      <label>Shortcode<span class="shortcode"><span>:</span><input name="name" placeholder="party_parrot" required maxlength="30" autocapitalize="off" spellcheck="false" autocomplete="off" pattern="[a-zA-Z0-9_\\-]+" title="Use letters, numbers, hyphens or underscores"><span>:</span></span></label>
      <p>Everyone in this workspace can use this emoji, even if you add it from a private conversation.</p>`,id?'Add and react':'Add and insert')
    const file=$('[name=image]',modal), name=$('[name=name]',modal)
    const pick=$('.emoji-upload button',modal), sample=$('.emoji-sample',modal)
    pick.onclick=()=>file.click()
    file.onchange=()=>{
      const selected=file.files[0]
      if (!selected) return
      const error=$('#error',modal)
      error.textContent=''
      if (selected.size>2*1024*1024 || !file.accept.split(',').includes(selected.type)) {
        error.textContent='Choose a PNG, JPEG, WebP or GIF up to 2 MB.'
        file.value=''
        sample.innerHTML=icon('smile',36)
        pick.textContent='Choose image'
        return
      }
      if (!name.value) name.value=selected.name.replace(/\.[^.]+$/,'').toLowerCase().replace(/[^a-z0-9_-]+/g,'_').slice(0,30)
      const preview=new Image()
      preview.alt='Emoji preview'
      preview.src=URL.createObjectURL(selected)
      preview.onload=preview.onerror=()=>URL.revokeObjectURL(preview.src)
      sample.replaceChildren(preview)
      pick.textContent='Change image'
      name.select()
    }
    pick.focus()
  }
  async function upload(form,fields) {
    const file=fields.image, box=destination
    if (!file.size) throw new Error('Choose an image first.')
    const data=await new Promise((resolve,reject)=>{
      const reader=new FileReader()
      reader.onload=()=>resolve(reader.result.split(',')[1])
      reader.onerror=()=>reject(new Error('Could not open this file.'))
      reader.readAsDataURL(file)
    })
    if (!form.isConnected || !modal.open) return
    const item=await api('addEmoji',{name:fields.name,data})
    refresh()
    if (!form.isConnected || !modal.open) return
    modal.close()
    if (fields.message!=='0') await api('react',{id:Number(fields.message),emoji:code(item)})
    else if (box?.isConnected) insert(box,code(item)+' ')
    toast(`Added ${code(item)} to this workspace`)
  }
  // Keep focus and the insertion point in the original composer.
  function suggest(input) {
    const prefix=input.value.slice(0,input.selectionStart)
    const match=prefix.match(/(?:^|\s):([a-zA-Z0-9_-]{1,30})$/)
    if (!match || input.selectionStart!==input.selectionEnd || prefix.split('`').length%2===0) {
      if ($('.emoji-suggest',popup)) closePopup()
      return
    }
    const query=match[1].toLowerCase()
    const matches=[...library.values()].filter(e=>e.name.includes(query)).sort((a,b)=>Number(b.name.startsWith(query))-Number(a.name.startsWith(query))).slice(0,5)
    if (!matches.length) return closePopup()
    pop(input,`<div class="emoji-suggest" role="listbox" aria-label="Custom emoji">${matches.map((item,i)=>
      `<button role="option" aria-selected="${!i}" class="row" data-act="complete-emoji" data-emoji="${esc(code(item))}" data-start="${input.selectionStart-query.length-1}">
        ${connected?image(code(item)):''}<span>${esc(code(item))}</span></button>`).join('')}</div>`)
  }
  function complete(el) {
    const input=$('textarea',destination)
    input.setSelectionRange(Number(el.dataset.start),input.selectionStart)
    insert(destination,el.dataset.emoji+' ')
  }
  function onKey(e) {
    if (popup.hidden || !destination?.contains(e.target) || !$('.emoji-suggest',popup)) return false
    const options=$$('button',popup), index=options.findIndex(o=>o.matches('[aria-selected=true]'))
    if (e.key==='ArrowDown'||e.key==='ArrowUp') {
      options[index].setAttribute('aria-selected','false')
      options[(index+(e.key==='ArrowDown'?1:-1)+options.length)%options.length].setAttribute('aria-selected','true')
    } else if (e.key==='Tab'||(e.key==='Enter'&&!e.shiftKey)) {
      options[index].click()
    } else {
      if (['ArrowLeft','ArrowRight','Home','End','Enter'].includes(e.key)) closePopup()
      return false
    }
    e.preventDefault()
    return true
  }
  return {update, image, expand, jumbo, picker, manage, remove, add, upload, suggest, complete, onKey}
})()
