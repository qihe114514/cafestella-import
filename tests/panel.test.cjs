const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.resolve(__dirname, '..');
const source = fs.readFileSync(path.join(root, 'web/app.js'), 'utf8');
const cloud = fs.readFileSync(path.join(root, 'src/host/cloud.rs'), 'utf8');
const server = fs.readFileSync(path.join(root, 'src/host/server.rs'), 'utf8');

function setup() {
  const elements = new Map();
  const element = () => ({
    innerHTML: '', textContent: '', style: {setProperty(){}},
    classList: {add(){}, remove(){}, toggle(){}},
    setAttribute(){}, querySelector(){return element()}, querySelectorAll(){return []},
  });
  const document = {
    body: {...element(), classList: {add(){}, remove(){}}},
    querySelector(selector) { if (!elements.has(selector)) elements.set(selector, element()); return elements.get(selector); },
    getElementById(id) { return elements.get(`#${id}`) || null; },
    activeElement: null,
  };
  const calls = [];
  const context = vm.createContext({
    document,
    location: {hash: `#${'a'.repeat(64)}`, pathname: '/', search: ''},
    history: {replaceState(...args) { calls.push(['history', ...args]); }},
    setTimeout(){}, clearTimeout(){}, setInterval(){}, navigator: {}, console,
    fetch: async (url, options) => {
      calls.push([url, options]);
      return {ok: true, status: 200, json: async()=>({}), text: async()=>''};
    },
  });
  vm.runInContext(source.slice(0, source.indexOf('// ---------- 启动：首屏 + 轮询')), context);
  return {context, calls, elements};
}

test('panel token is read from the fragment and removed from browser history', async () => {
  const {context, calls} = setup();
  assert.deepEqual(calls[0], ['history', null, '', '/']);
  await vm.runInContext('fetchState()', context);
  await vm.runInContext("act('connect')", context);
  for (const [url, options] of calls.slice(1)) {
    assert.match(url, /^\/api\//);
    assert.equal(options.headers['X-Stella-Token'], 'a'.repeat(64));
  }
  assert.match(server, /panel_auth::api_allowed\(&request\.path, token, header\(&request, "x-stella-token"\)\)/);
});

test('account page uses the current shared AstroBox account and exposes sync', () => {
  const {context} = setup();
  vm.runInContext("S={accountAuth:'authorized',cloudPhase:'synced',cloudQq:'123456789',cloudAccountName:'Shared account'}", context);
  const html = vm.runInContext('accountHTML()', context);
  assert.match(html, /Shared account/);
  assert.match(html, /QQ 123456789/);
  assert.match(html, /onclick="act\('cloud-sync'\)"/);
  assert.doesNotMatch(html, /cloud-migrate|账号已切换|迁移存档/);
});

test('cloud save routes are game-specific while account authorization stays shared', () => {
  assert.match(cloud, /const GAME_SESSION: &str = "\/games\/cafestella\/session"/);
  assert.match(cloud, /const GAME_SAVES: &str = "\/games\/cafestella\/saves"/);
  assert.match(cloud, /"\/account\/device-authorization"/);
  assert.match(cloud, /"\/account\/device-authorization\/redeem"/);
  assert.match(cloud, /verify_game\(&latest\)/);
  assert.match(cloud, /verify_game\(&value\)/);
  assert.match(cloud, /verify_current_account\(&run\)\.await\?/);
});
