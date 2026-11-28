const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const root = path.resolve(__dirname, '..');
const source = fs.readFileSync(path.join(root, 'web/app.js'), 'utf8');
const server = fs.readFileSync(path.join(root, 'src/host/server.rs'), 'utf8');
const plugin = fs.readFileSync(path.join(root, 'src/lib.rs'), 'utf8');
function setup() {
  const elements = new Map();
  const element = () => ({ innerHTML: '', textContent: '', classList: { add(){}, remove(){}, toggle(){} }, setAttribute(){}, querySelectorAll(){return []} });
  const document = { body: element(), querySelector(s) { if (!elements.has(s)) elements.set(s, element()); return elements.get(s); }, getElementById(){return null}, activeElement: null };
  const calls = [];
  const context = vm.createContext({document, location:{hash:'#'+'a'.repeat(64), pathname:'/'}, history:{replaceState(...args){calls.push(args)}}, setTimeout(){}, clearTimeout(){}, setInterval(){}, navigator:{}, fetch: async (url, options) => { calls.push([url, options]); return {ok:true, json:async()=>({}), text:async()=>''}; }, console});
  vm.runInContext(source.replace(/fetchState\(\);\s*setInterval\(fetchState, 700\);[^\n]*\nsetInterval\(tickCountdown, 1000\);[^\n]*/, ''), context);
  return { context, calls, elements };
}
test('both API calls use fragment token and fragment is removed', async () => {
  const {context, calls} = setup();
  assert.deepEqual(calls[0], [null, '', '/']);
  await vm.runInContext('fetchState()', context);
  await vm.runInContext("act('connect')", context);
  for (const [url, options] of calls.slice(1)) {
    assert.match(url, /^\/api\//);
    assert.equal(options.headers['X-Stella-Token'], 'a'.repeat(64));
  }
  assert.match(server, /panel_auth::api_allowed\(&request\.path, &token, header\(&request, "x-stella-token"\)\)/);
});
test('normal panel opening checks probe delivery and the fallback skips it', () => {
  assert.match(plugin, /async fn send_panel_probe\(\)[\s\S]*get_connected_device_list\(\),[\s\S]*查询在线手环超时[\s\S]*send_message\(&device\.addr, &payload\)/);
  assert.match(plugin, /let result = send_panel_probe\(\)\.await;[\s\S]*state\.probe_send_failed = result\.is_err\(\);[\s\S]*if let Err\(message\) = result \{\s*set_status\(StatusKind::Warn, message\);\s*render\(\);\s*\} else \{\s*server::reopen\(\)\.await;/);
  assert.match(plugin, /Action::OpenPanel => open_panel_after_probe\(\)\.await,/);
  assert.match(plugin, /Action::OpenPanelAnyway => \{\s*if update\(\|state\| !state\.native_ui && state\.probe_send_failed\) \{\s*server::reopen\(\)\.await;/);
  assert.match(server, /matches!\(action, Action::OpenPanel \| Action::OpenPanelAnyway/);
});
test('device alive changes signature and enables sync', () => {
  const {context} = setup();
  vm.runInContext("S={device:{connected:true,alive:false},library:[{id:'成人资源1',number:0,title:'补全资源包',files:1054,bytes:17009182,installed:false}],lineFilter:'栞那线'}", context);
  const old = vm.runInContext('structureSig()', context);
  assert.match(vm.runInContext('pushHTML()', context), /disabled[^>]*onclick="act\('sync:0'\)"/);
  vm.runInContext('S.device.alive=true', context);
  assert.notEqual(vm.runInContext('structureSig()', context), old);
  const html = vm.runInContext('pushHTML()', context);
  assert.match(html, /补全资源包/);
  assert.match(html, /1054 个文件/);
  assert.match(html, /同步剩余 1 个资源包/);
  assert.doesNotMatch(html, /按路线|该线路下没有章节/);
  assert.match(html, /onclick="act\('sync:0'\)"/);
  assert.doesNotMatch(html, /disabled[^>]*onclick="act\('sync:0'\)"/);
});
test('account authorization, device claim and forget confirmation', () => {
  const {context, elements} = setup();
  vm.runInContext("S={accountAuth:'idle'}", context);
  let html = vm.runInContext('accountHTML()', context);
  assert.match(html, /cloud-authorize/);
  assert.doesNotMatch(html, /cloud-binding-code/);
  assert.match(html, /confirmForgetAccount/);
  vm.runInContext("S={accountAuth:'denied',cloudDetail:'无法保存授权清除结果'}", context);
  html = vm.runInContext('accountHTML()', context);
  assert.match(html, /confirmForgetAccount/);
  assert.match(html, /无法保存授权清除结果/);
  vm.runInContext("S={accountAuth:'error',cloudDetail:'失败 <原因>'}", context);
  assert.match(vm.runInContext('accountHTML()', context), /失败 &lt;原因&gt;/);
  vm.runInContext("S={accountAuth:'authorized',cloudPhase:'unbound',cloudAccountName:'Alice'}", context);
  html = vm.runInContext('accountHTML()', context);
  assert.match(html, /生成授权命令/);
  assert.match(html, /confirmForgetAccount/);
  vm.runInContext("S.cloudPhase='waiting-binding'; S.cloudCode='授权123'; S.cloudExpiresAt='2999-01-01T00:00:00Z'", context);
  html = vm.runInContext('accountHTML()', context);
  assert.match(html, /领取凭证/);
  assert.match(html, /cloud-session/);
  vm.runInContext('confirmForgetAccount()', context);
  assert.match(elements.get('#sheet').innerHTML, /cloud-forget/);
  assert.match(elements.get('#sheet').innerHTML, /云端存档和 QQ 绑定不会被删除/);
});

test('account switch blocks sync until save migration is explicitly confirmed', () => {
  const {context} = setup();
  vm.runInContext("S={accountAuth:'authorized',cloudPhase:'synced',cloudQq:'12***89',cloudMigrationPending:true,cloudMigrationReady:false}", context);
  let html = vm.runInContext('accountHTML()', context);
  assert.match(html, /账号已切换。确认前不会同步/);
  assert.match(html, /先完成 AstroBox 授权与 QQ 绑定/);
  assert.doesNotMatch(html, /onclick="act\('cloud-sync'\)"/);
  assert.doesNotMatch(html, /onclick="act\('cloud-migrate'\)"/);

  vm.runInContext('S.cloudMigrationReady=true', context);
  html = vm.runInContext('accountHTML()', context);
  assert.match(html, /onclick="act\('cloud-migrate'\)"/);
  assert.doesNotMatch(html, /onclick="act\('cloud-sync'\)"/);
});

test('status updates render escaped message on every tab', () => {
  const {context, elements} = setup();
  vm.runInContext("S={device:{},status:'失败 <信息>',statusKind:'bad'}; tab='settings'; render(false)", context);
  assert.match(elements.get('#view').innerHTML, /notice bad[^>]*>失败 &lt;信息&gt;/);
  const old = vm.runInContext('structureSig()', context);
  vm.runInContext("S.status='已完成'; S.statusKind='good'; render(false)", context);
  assert.notEqual(vm.runInContext('structureSig()', context), old);
  assert.match(elements.get('#view').innerHTML, /notice good[^>]*>已完成/);
});
