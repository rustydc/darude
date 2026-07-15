// Scene recorder for docs/demo-video.md ("Mine, Ours, Everyone's").
//
// Drives the REAL shell in Chromium and captures one .webm per scene
// under demo/video/takes/. Every agent reply is llm-fake's scripted
// demo mode (stage-video-world.sh), so the tool calls, badges, audit
// rows, and errors on screen are all genuine platform behavior.
//
//   node demo/video/record.mjs           # all scenes
//   node demo/video/record.mjs s05 s06   # just these
//
// Run demo/video/reset-take.sh first for a pristine take.
import { chromium } from 'playwright';
import { readFileSync, mkdirSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const TAKES = path.join(HERE, 'takes');
mkdirSync(TAKES, { recursive: true });

const env = Object.fromEntries(
  readFileSync(path.join(HERE, 'world.env'), 'utf8')
    .split('\n').filter(Boolean).map(l => l.split('=')));
const BASE = env.BASE || 'http://localhost:7777';
const SIZE = { width: 1920, height: 1080 };
const HANDLE = process.env.ADMIN_HANDLE || 'dev';
const PASSWORD = process.env.ADMIN_PASSWORD || 'dev-password-1234';

const browser = await chromium.launch({ executablePath: '/opt/pw-browsers/chromium' });

async function login(page) {
  await page.goto(`${BASE}/login`);
  await page.fill('#handle', HANDLE);
  await page.fill('#password', PASSWORD);
  await page.click('button');
  await page.waitForSelector('#nav', { timeout: 15000 });
  await page.waitForTimeout(1200);
}

// Each scene records in its own context so it lands in its own file.
async function scene(name, fn, opts = {}) {
  const ctx = await browser.newContext({
    viewport: SIZE,
    recordVideo: { dir: TAKES, size: SIZE },
    ...opts,
  });
  const page = await ctx.newPage();
  try {
    await fn(page, ctx);
  } catch (e) {
    await page.screenshot({ path: path.join(TAKES, `${name}-error.png`) }).catch(() => {});
    console.error(`scene ${name} FAILED: ${e.message.split('\n')[0]}`);
    throw e;
  } finally {
    const video = page.video();
    await ctx.close();
    if (video) {
      const p = await video.path();
      const { renameSync } = await import('node:fs');
      renameSync(p, path.join(TAKES, `${name}.webm`));
      console.log(`scene ${name}: recorded`);
    }
  }
}

const frameOf = (page) => page.frameLocator('iframe').first();

async function openGrain(page, label) {
  await page.click(`#grain-list >> text=${label}`);
  await page.waitForTimeout(2500);
}

// Hide the model picker inside the chat iframe — presentation only.
async function tidyChat(page) {
  for (const f of page.frames()) {
    if (f.url().includes('/app/') || f.url().includes('.localhost')) {
      await f.evaluate(() => {
        const s = document.querySelector('select#model, footer select, select');
        if (s) s.style.display = 'none';
      }).catch(() => {});
    }
  }
}

// Type a prompt like a human, send, and wait for the scripted reply's
// closing words to stream in.
async function chatTurn(page, text, doneText, { settle = 2500 } = {}) {
  const frame = frameOf(page);
  // Type FIRST: the send button is disabled both while a turn is in
  // flight and while the input is empty, so "typed text + enabled
  // button" is the one reliable idle signal.
  await frame.locator('#input').click();
  await page.keyboard.type(text, { delay: 34 });
  await frame.locator('#send:enabled').waitFor({ timeout: 120000 });
  await page.waitForTimeout(300);
  await frame.locator('#send').click();
  await frame.locator(`.msg >> text=${doneText}`).waitFor({ timeout: 90000 });
  await page.waitForTimeout(settle);
}

const SCENES = {
  // --- title cards -----------------------------------------------------
  async s01(page) {
    await page.goto('file://' + path.join(HERE, 'title.html') + '?m=open');
    await page.waitForTimeout(21000);
  },
  async s13(page) {
    await page.goto('file://' + path.join(HERE, 'title.html') + '?m=close');
    await page.waitForTimeout(27000);
  },

  // --- vignette I: MINE -------------------------------------------------
  async s02(page) {
    await login(page);           // lands on the dashboard: the shelf
    await page.waitForTimeout(6000);
    await openGrain(page, 'TARS');
    await tidyChat(page);
    await page.waitForTimeout(8000);
  },
  async s03(page) {
    await login(page);
    await openGrain(page, 'TARS');
    await tidyChat(page);
    await chatTurn(page, 'Morning. Anything good in the feeds?', 'suspiciously achievable', { settle: 2200 });
    await chatTurn(page, "What's on the board for today?", 'pancake campaign', { settle: 2200 });
    await chatTurn(page, 'How much have we spent eating out this month?', 'about even with June', { settle: 2200 });
    await chatTurn(page, 'Remind me Wednesday night to defrost the chicken.', 'improvise', { settle: 2500 });
  },
  async s04(page) {
    await login(page);
    await page.click('#nav >> text=audit');
    await page.waitForTimeout(9000);
  },

  // --- vignette II: OURS ------------------------------------------------
  async s05(page) {
    await login(page);
    await openGrain(page, 'TARS');
    await tidyChat(page);
    await chatTurn(page,
      "What should we do with the chicken in the freezer? Pick something from our recipes and put what we're missing on the grocery list.",
      "weren't consulted", { settle: 2500 });
    // show the result where the family sees it: the grocery list + board
    await openGrain(page, 'Family Recipes');
    await page.waitForTimeout(4000);
    const mealie = frameOf(page);
    await mealie.locator('text=Shopping Lists').first().click().catch(() => {});
    await page.waitForTimeout(2500);
    await mealie.locator('text=Groceries').first().click().catch(() => {});
    await page.waitForTimeout(3000);
    // Mealie renders the list grouped by label, collapsed — open it
    await mealie.locator('text=No Label').first().click().catch(() => {});
    await page.waitForTimeout(6000);
    await openGrain(page, 'Family Board');
    await page.waitForTimeout(6000);
  },
  async s06(page) {
    await login(page);
    await openGrain(page, 'CASE');
    await tidyChat(page);
    await chatTurn(page, 'add candy to the grocery list', 'or a parent', { settle: 4000 });
  },
  async s07(page) {
    await login(page);
    await page.click('#nav >> text=capabilities');
    await page.waitForTimeout(10000);
  },

  // --- vignette III: EVERYONE'S ------------------------------------------
  async s08(page, ctx) {
    await login(page);
    await openGrain(page, 'TARS');
    await tidyChat(page);
    await chatTurn(page, 'Make an album of the lake weekend.', 'the sunset one', { settle: 2000 });
    await openGrain(page, 'Family Photos');
    await page.waitForTimeout(6000);
    // Grandma's phone: a fresh anonymous context redeems the link.
    const link = await page.evaluate(async (id) => {
      const r = await fetch(`/api/instances/${id}/share-link`, {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ permissions: ['read', 'write'], allowAnonymous: true, tag: 'grandma' }),
      });
      return (await r.json()).url;
    }, env.PP);
    const anon = await ctx.browser().newContext({
      viewport: { width: 640, height: 1080 },
      recordVideo: { dir: TAKES, size: { width: 640, height: 1080 } },
    });
    const gp = await anon.newPage();
    await gp.goto(`${BASE}${link}`);
    await gp.waitForTimeout(9000);
    const v = gp.video(); await anon.close();
    if (v) {
      const { renameSync } = await import('node:fs');
      renameSync(await v.path(), path.join(TAKES, 's08b-grandma.webm'));
    }
  },
  async s09(page, ctx) {
    await login(page);
    // the friend joins the trip doc via an anonymous co-edit link
    const link = await page.evaluate(async (id) => {
      const r = await fetch(`/api/instances/${id}/share-link`, {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ permissions: ['read', 'write'], allowAnonymous: true, tag: 'friend' }),
      });
      return (await r.json()).url;
    }, env.HD);
    const friend = await ctx.browser().newContext({
      viewport: SIZE, recordVideo: { dir: TAKES, size: SIZE },
    });
    const fp = await friend.newPage();
    await fp.goto(`${BASE}${link}`);
    await fp.waitForTimeout(7000);
    // friend clicks into the editor pane and types, human-style
    await fp.locator('.CodeMirror').first().click().catch(async () => {
      await fp.locator('textarea, [contenteditable]').first().click().catch(() => {});
    });
    await fp.keyboard.type('also: who is bringing the kayaks?\n\n', { delay: 70 }).catch(() => {});
    await fp.waitForTimeout(1500);
    // meanwhile TARS drafts the packing list (scripted turn, via API) —
    // the replaceAll lands in the same live doc under the friend's cursor
    await page.evaluate(async (chat) => {
      await fetch(`/app/${chat}/api/conversations/c1/send`, {
        method: 'POST', headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ content: 'Start a packing list in the trip doc — camping, five families, three days.' }),
      });
    }, env.VTARS);
    await fp.waitForTimeout(15000);
    const v = fp.video(); await friend.close();
    if (v) {
      const { renameSync } = await import('node:fs');
      // distinct name: the outer scene() wrapper writes s09.webm from the
      // MAIN page's recording and would clobber this file otherwise
      renameSync(await v.path(), path.join(TAKES, 's09-friend.webm'));
    }
  },
  async s10b(page) {
    // the tool-lowering beat: TARS's caps panel, every capability
    // lowered to the tool chips the model (and code-exec, and Grist
    // formulas) actually call — docs/tool-calling-conventions.md
    await login(page);
    await openGrain(page, 'TARS');
    await tidyChat(page);
    const frame = frameOf(page);
    await frame.locator('#toolsBtn').click();
    await page.waitForTimeout(9000);
    await frame.locator('#tools .inner').evaluate((el) => {
      el.parentElement.scrollTop = el.parentElement.scrollHeight / 3;
    }).catch(() => {});
    await page.waitForTimeout(9000);
  },
  async s10(page) {
    await login(page);
    await page.click('#nav >> text=share-links');
    await page.waitForTimeout(4000);
    page.on('dialog', (d) => d.accept());
    const row = page.locator('tr', { hasText: 'Reunion Trip Plan' }).first();
    await row.locator('button:has-text("revoke"), button:has-text("sever")').first().click().catch(() => {});
    await page.waitForTimeout(5000);
  },

  // --- the leash ---------------------------------------------------------
  async s11(page) {
    await login(page);
    await page.click('#nav >> text=audit');
    await page.waitForTimeout(6000);
    await page.mouse.wheel(0, 500);
    await page.waitForTimeout(8000);
  },
  async s12(page) {
    await login(page);
    await page.click('#nav >> text=capabilities');
    await page.waitForTimeout(2500);
    // bring the TARS → Family Photos offer row into frame
    const row = page.locator('tr', { hasText: 'Family Photos' })
      .filter({ hasText: 'photos' }).first();
    await row.scrollIntoViewIfNeeded().catch(async () => {
      await page.mouse.wheel(0, 900);
    });
    await page.waitForTimeout(2500);
    // sever it — the row's status pill flips to `severed` live on
    // camera (the shell's SSE stream), no mouse hunting required
    await page.evaluate(async ({ chat, photos }) => {
      const caps = await (await fetch('/api/capabilities')).json();
      const cap = caps.find((c) =>
        c.subject_id === chat && c.object_id === photos && !c.revoked_at);
      if (cap) await fetch(`/api/capabilities/${cap.id}/sever`, { method: 'POST' });
    }, { chat: env.VTARS, photos: env.PP });
    await page.waitForTimeout(4500);
    await openGrain(page, 'TARS');
    await tidyChat(page);
    await chatTurn(page, 'Add another photo to the lake album.', 'from the shell', { settle: 5000 });
  },
};

const wanted = process.argv.slice(2);
for (const [name, fn] of Object.entries(SCENES)) {
  if (wanted.length && !wanted.includes(name)) continue;
  await scene(name, fn);
}
await browser.close();
