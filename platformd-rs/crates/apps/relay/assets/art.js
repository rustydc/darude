
const strokes = {
  activity:'M2 12h5l3-8 4 16 3-8h5',
  archive:'M3 4h18v4H3zM5 8v12h14V8m-9 4h4',
  organize:'M4 7h6m4 0h6M4 17h10m4 0h2M10 5v4h4V5zM14 15v4h4v-4z',
  grip:'M9 5v.5M15 5v.5M9 12v.5M15 12v.5M9 19v.5M15 19v.5',
  up:'m6 15 6-6 6 6',
  external:'M14 4h6v6M20 4 10 14M10 5H5a1 1 0 0 0-1 1v13a1 1 0 0 0 1 1h13a1 1 0 0 0 1-1v-5',
  bell:'M5 10a7 7 0 0 1 14 0v4l2 4H3l2-4V10m5 11q2 2 4 0',
  cloud:'M6 18a5 5 0 0 1-1-10 7 7 0 0 1 14 1 4.5 4.5 0 0 1-1 9M12 10v12m-4-4 4 4 4-4',
  phone:'M8 2h8q2 0 2 2v16q0 2-2 2H8q-2 0-2-2V4q0-2 2-2M11 18h2',
  bot:'M12 3v4M5 7h14q2 0 2 2v9q0 2-2 2H5q-2 0-2-2V9q0-2 2-2M8 12v2m8-2v2m-6 3h4',
  hash:'M10 3 6 21M18 3l-4 18M4 9h17M3 15h17',
  search:'M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0m-2 5 6 6',
  pen:'M11 5H5a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2v-6m-9 1 1-4 8-8 3 3-8 8-4 1Z',
  chat:'M21 11.5a9 8.5 0 0 1-13 7.6L3 21l1.6-4.7A9 8.5 0 1 1 21 11.5Z',
  thread:'M17 10V6a3 3 0 0 0-3-3H6a3 3 0 0 0-3 3v11l4-3h3m0-2q0-2 2-2h7q2 0 2 2v9l-4-3h-5q-2 0-2-2Z',
  saved:'M6 21V5a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2v16l-6-4Z',
  plus:'M5 12h14M12 5v14', x:'M6 6l12 12M18 6 6 18',
  people:'M14 21v-2a5 5 0 0 0-5-5H7a5 5 0 0 0-5 5v2m13-7a6 6 0 0 1 7 6M12 7a4 4 0 1 1-8 0 4 4 0 1 1 8 0m4-4a4 4 0 0 1 0 8',
  invite:'M16 21a6 6 0 0 0-6-6H8a6 6 0 0 0-6 6M13 7a4 4 0 1 1-8 0 4 4 0 1 1 8 0m3 4h6m-3-3v6',
  pin:'m15 3 6 6m-1-1-5 5-1 5-8-8 5-1 5-5m-6 10-7 7',
  at:'M16 12a4 4 0 1 1-8 0 4 4 0 1 1 8 0m0-4v6c0 4 6 2 6-2a10 10 0 1 0-5 8.7',
  smile:'M22 12a10 10 0 1 1-20 0 10 10 0 1 1 20 0M8 14q4 5 8 0M9 9v.5m6 0V9',
  send:'m3 3 18 9-18 9 3-9Zm3 9h14',
  gallery:'M5 3h14q2 0 2 2v14q0 2-2 2H5q-2 0-2-2V5q0-2 2-2ZM3 17l5-5 4 4 4-5 5 6M13 8a1.6 1.6 0 1 1-3.2 0 1.6 1.6 0 1 1 3.2 0Z',
  folder:'M4 5h5l2 2h9q2 0 2 2v9q0 2-2 2H4q-2 0-2-2V7q0-2 2-2ZM2 10h20',
  still:'M4 7h3l2-3h6l2 3h3q2 0 2 2v9q0 2-2 2H4q-2 0-2-2V9q0-2 2-2ZM16 13a4 4 0 1 1-8 0 4 4 0 1 1 8 0Z',
  clip:'m21 11-9 9a6 6 0 0 1-8.5-8.5L13 2a4 4 0 0 1 5.6 5.7l-9 9a2 2 0 0 1-2.8-2.9L15 6',
  down:'m6 9 6 6 6-6', right:'m9 6 6 6-6 6',
  more:'M5 12h.5m6.25 0h.5m6.25 0h.5', menu:'M3 6h18M3 12h18M3 18h18',
  lock:'M5 10h14v11H5zM8 10V7a4 4 0 0 1 8 0v3',
  trash:'M3 6h18M9 6V3h6v3m4 0-1 15H6L5 6m5 4v7m4 0v-7',
  file:'M5 3h9l5 5v13H5zM14 3v6h5M9 13h6m-6 4h5',
  copy:'M9 9h12v12H9zM5 15H3V3h12v2',
  check:'m4 12 5 5L20 6', arrow:'M12 4v16m-6-6 6 6 6-6',
  sun:'M17 12a5 5 0 1 1-10 0 5 5 0 1 1 10 0M12 2v1m0 18v1M2 12h1m18 0h1M5 5l1 1m12 12 1 1M5 19l1-1M18 6l1-1',
  moon:'M20 15A9 9 0 0 1 9 3a9 9 0 1 0 11 12Z'
}
function icon(type, size = 18) {
  return `<svg width="${size}" height="${size}" aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="${type==='more'?3.4:1.85}" stroke-linecap="round" stroke-linejoin="round"><path d="${strokes[type]}"/></svg>`
}

// A small set of locally drawn portraits keeps profiles recognizable without an image host.
function portrait(index, size = 36) {
  const [bg,skin,hair,shirt] = [
    ['ffd0a3','ffc198','453447','f66742'],['b8d8eb','b56747','34283e','3c589e'],
    ['d4c1fc','ffe0bd','ce683d','7251b8'],['a7ded1','75422e','2d263a','f19a51'],
    ['ffc3c8','db8760','542f45','7e3b72'],['f5d584','ffcb95','563935','398787'],
    ['afc9fc','f4ad86','332942','444987'],['b8dca2','ad674b','4a3138','296f5b']
  ][index]
  const curls = index%3===1
  return `<svg width="${size}" height="${size}" class="portrait" aria-hidden="true" viewBox="0 0 48 48">
    <path fill="#${bg}" d="M0 0h48v48H0z"/>
    <g fill="#${hair}">${curls?'<circle cx="22" cy="19" r="16"/><circle cx="35" cy="19" r="7"/><circle cx="14" cy="9" r="7"/>':
     index%3===2?'<path d="M7 38Q4 5 24 5t17 33Z"/>':'<ellipse cx="23" cy="20" rx="15" ry="14"/>'}</g>
    <path fill="#${shirt}" d="M4 49q2-14 20-14t20 14"/>
    <g fill="#${skin}"><rect x="19" y="28" width="11" height="11" rx="5"/><rect x="13" y="10" width="23" height="25" rx="11"/><circle cx="13" cy="24" r="3"/></g>
    <path fill="#${hair}" d="${curls?'M10 9q14-7 26 1 4 13-9 6-6 6-11 1l-3 6Z':index%2?'M12 23Q9 6 24 6q13 0 13 14L23 12Z':'M10 20Q6 9 19 7L33 3q9 11-5 13l-10-1-5 9Z'}"/>
    <g stroke="#302337" stroke-linecap="round" stroke-width="2" fill="none"><path d="M21 22v1m10-1v1m-8 5q3 3 6 0" />
    ${[0,3,6].includes(index)?'<g stroke-width="1.4"><circle cx="20" cy="23" r="4"/><circle cx="32" cy="23" r="4"/><path d="M24 23h4m-12 0-3-1"/></g>':''}</g>
  </svg>`
}
