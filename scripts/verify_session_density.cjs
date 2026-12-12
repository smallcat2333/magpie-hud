// Run from the repository root with playwright-core and Chrome (or HUD_BROWSER=msedge).
const { chromium } = require('playwright-core');
const path = require('node:path');
const assert = require('node:assert/strict');

(async () => {
  const browser = await chromium.launch({ channel: process.env.HUD_BROWSER || 'chrome', headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 682, height: 888 }, reducedMotion: 'reduce' });
    const errors = [];
    page.on('pageerror', e => { errors.push(e.message); console.error(e); });
    await page.route('http://localhost/**', route => route.fulfill({
      path: path.resolve('ui', '.' + new URL(route.request().url()).pathname)
    }));
    await page.goto('http://localhost/index.html?preview=1');
    await page.waitForFunction(() => document.querySelector('#watch-label').textContent.includes('演示'));
    await page.evaluate(() => {
      let revision = 0;
      window.feed = (n, decisions = [], childCount = 0, active = n) => {
        const daily = { requests: 1240, tokens: 127000000, hourly: Array.from({length:24}, () => ({ tokens:0, cost:null })) };
        const sessions = Array.from({length:n}, (_, i) => {
          const id = 's' + i, label = i < 9 ? 'RoomTour' : '窗口布局 ' + i;
          const note = { time: '11:42:47', kind: '进行中', text: label + ' · Codex CLI (gpt-6.3-astra)' };
          const card = { id:'r' + i, sessionId:id, state:i < active ? 'running' : 'success', current:true, account:'Codex CLI', provider:'codex',
            model:'gpt-6.3-astra', effort:i===3?'medium':'high', tokens:i===1?null:35700, tokensPerSecond:i===1?null:i===3?291.5:63.1,
            time:'11:42:47', updatedAt:new Date().toISOString(), detail:'test', note };
          return { id, label, agent:'Codex CLI', routes:[card], daily, notes:[note,{}],
            subagents:Array.from({length:i===0?childCount:0}, (_, j) => ({...card, id:'child'+j, subagentId:'a'+j})) };
        });
        window.dispatchEvent(new CustomEvent('hud-preview-snapshot',{detail:{revision:++revision, sessions, decisions,
          date:'2026-12-12', latestDate:'2026-12-12', earliestDate:'2026-12-12', state:'ready', daily, notes:[{},{}],
          magpieHost:'127.0.0.1:3425', quotas:[], modelUsage:[], agentStats:[], recentRequests:[]}}));
      };
    });
    const feed = (...args) => page.evaluate(values => window.feed(...values), args);
    const inspect = async name => {
      await page.waitForTimeout(120);
      const result = await page.evaluate(() => {
        const rows = document.querySelector('#routes'), card = rows.querySelector('.route-card');
        const panel = document.querySelector('#decision-route');
        const metricsStacked = [...rows.querySelectorAll('.session-group > .route-card')].every(el=>{
          const tokens = el.querySelector('.card-tokens').getBoundingClientRect();
          const speed = el.querySelector('.card-tps').getBoundingClientRect();
          const bounds = el.getBoundingClientRect();
          return tokens.bottom <= speed.top && Math.abs(tokens.right-speed.right)<1 &&
            tokens.top>=bounds.top && speed.bottom<=bounds.bottom && speed.right<=bounds.right;
        });
        return { n:rows.childElementCount, compact:rows.classList.contains('compact'),
          snug:rows.classList.contains('snug'), metricsStacked, filled:rows.clientHeight,
          area:rows.parentElement.clientHeight, overflow:rows.scrollHeight-rows.clientHeight,
          height:card?.offsetHeight, width:card?.clientWidth,
          clipped:[...rows.querySelectorAll('.session-group > .route-card')].some(el=>el.scrollWidth>el.clientWidth+1 || el.scrollHeight>el.clientHeight+1),
          hidden:panel.hidden, panelHeight:panel.offsetHeight, title:card?.querySelector('.session-title').clientWidth };
      });
      console.log(name,JSON.stringify(result));
      if (process.env.HUD_SCREEN) await page.screenshot({path:'.codex_tmp/auto-'+name+'.png'});
      return result;
    };
    await page.setViewportSize({width:592,height:888});
    await feed(10);
    await feed(10,[],0,3);
    const ten = await inspect('ten');
    assert.ok(ten.snug && ten.n===10 && ten.filled>=ten.area*.95);
    assert.ok(!ten.clipped && ten.metricsStacked && !ten.overflow);
    for (const n of [12,14,15,16]) {
      await feed(n);
      const mid = await inspect('density'+n);
      assert.equal(mid.compact,n>14);
      assert.ok(mid.filled>=mid.area*.95 && mid.metricsStacked && !mid.clipped && !mid.overflow);
    }
    await feed(0);
    await feed(19);
    const narrow = await inspect('narrow');
    assert.ok(narrow.compact && narrow.metricsStacked && narrow.title>=60);
    await page.setViewportSize({width:682,height:888});
    const first = await inspect('many');
    assert.equal(first.compact,true);
    assert.equal(first.n,19);
    assert.equal(first.overflow,0);
    assert.equal(first.hidden,true);
    const decision = { id:'x',session:'s0',label:'RoomTour',state:'running',active:true,phase:'upstream',
      stages:[{key:'a',confirmed:true,group:{name:'自动路由'}}],attempts:[{model:'gpt-6.3-astra',state:'running'}] };
    await feed(19,[decision]);
    const floating = await inspect('decision');
    assert.equal(floating.hidden,false);
    assert.equal(floating.area,first.area);
    await page.locator('.decision-heading').click();
    const collapsed = await inspect('collapsed');
    assert.ok(collapsed.panelHeight > 0 && collapsed.panelHeight < 40);
    await page.locator('.decision-heading').click();
    await page.mouse.move(0,0);
    await feed(19);
    assert.equal((await inspect('cleared')).hidden,true);
    const button=page.locator('#routes .route-card').first();
    assert.equal(await button.locator('.session-title').getAttribute('data-ordinal'),'#01');
    await button.hover();
    await page.waitForTimeout(500);
    assert.equal(await button.evaluate(el => el.offsetHeight),first.height);
    await button.click();
    assert.equal(await button.evaluate(el => el.offsetHeight),68);
    await button.click();
    assert.equal(await button.evaluate(el => el.offsetHeight),first.height);
    await page.mouse.move(0,0);
    for (const width of [1120,850,680,592,520,519,360]) {
      await page.setViewportSize({width,height:620});
      const state=await inspect('width'+width);
      assert.equal(state.n,19);
      assert.equal(state.compact,true);
      assert.ok(!state.clipped && state.metricsStacked && state.title>30);
    }
    await page.setViewportSize({width:900,height:660});
    await feed(3);
    assert.equal((await inspect('few')).compact,false);
    await page.setViewportSize({width:900,height:300});
    assert.equal((await inspect('short')).snug,true);
    await page.setViewportSize({width:900,height:660});
    assert.equal((await inspect('restored')).compact,false);
    await feed(3,[],10);
    assert.equal((await inspect('children')).snug,true);
    assert.equal(await page.locator('.subagent-row').count(),10);
    await feed(34);
    const overflow = await inspect('overflow');
    assert.ok(overflow.n === 34 && overflow.overflow > 0);
    await feed(0);
    await feed(2);
    assert.equal((await inspect('reset')).compact,false);
    assert.deepEqual(errors,[]);
    console.log('Session density, expansion, resize, overflow and floating decisions passed.');
    await page.close();
  } finally { await browser.close(); }
})().catch(e=>{console.error(e);process.exitCode=1});
