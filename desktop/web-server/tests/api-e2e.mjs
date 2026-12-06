// End-to-end test of Rove's public API against the real rove-web binary and,
// with a worker, a real sandbox client.
//
// A stand-in Discord (only its sign-in) and a webhook receiver run in this
// process; rove-web runs as it would on the runner, pointed at them. Nothing
// here talks to the real Discord or Roblox.
//
//   node desktop/web-server/tests/api-e2e.mjs <path to rove-web> <worker>
//
// It signs in with Discord, makes a key in Settings' way, lists clients,
// starts a sandbox, runs Luau (results, errors, a yielding script), reads the
// event stream and the logs, gets signed webhooks, stops the client, and
// revokes the key.
import { spawn } from 'node:child_process';
import { createHash, createHmac, randomBytes } from 'node:crypto';
import { mkdtempSync, rmSync } from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';

const [binary, worker] = process.argv.slice(2);
if (!binary || !worker) { console.error('usage: node api-e2e.mjs <rove-web> <worker>'); process.exit(2); }

const ANA = '323456789012345678';
let failures = 0;
const ok = (cond, what) => { console.log(`${cond ? 'ok  ' : 'FAIL'} ${what}`); if (!cond) failures++; return cond; };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(check, what, ms = 30_000) {
  const end = Date.now() + ms;
  while (Date.now() < end) { const v = await check(); if (v) return v; await sleep(150); }
  ok(false, `timed out: ${what}`);
  return null;
}
const readBody = (req) => new Promise((r) => { const parts = []; req.on('data', (d) => parts.push(d)); req.on('end', () => r(Buffer.concat(parts))); });
const json = (res, status, body) => { res.writeHead(status, { 'content-type': 'application/json' }); res.end(JSON.stringify(body)); };

// ---------- the stand-in Discord (sign-in only) ----------
const discord = http.createServer(async (req, res) => {
  const url = new URL(req.url, 'http://x');
  await readBody(req);
  if (url.pathname === '/oauth2/authorize') {
    const back = new URL(url.searchParams.get('redirect_uri'));
    back.searchParams.set('code', 'code-' + randomBytes(4).toString('hex'));
    back.searchParams.set('state', url.searchParams.get('state'));
    res.writeHead(302, { location: back.toString() }); return res.end();
  }
  if (url.pathname === '/api/oauth2/token') return json(res, 200, { access_token: 'access', token_type: 'Bearer' });
  if (url.pathname === '/api/users/@me') return json(res, 200, { id: ANA, username: 'ana', global_name: 'Ana' });
  return json(res, 404, {});
});

// ---------- a webhook receiver ----------
const HOOK_SECRET = 'e2e-webhook-secret-' + randomBytes(8).toString('hex');
const deliveries = [];
const receiver = http.createServer(async (req, res) => {
  const body = await readBody(req);
  const ts = req.headers['x-rove-timestamp'];
  const expected = 'v1=' + createHmac('sha256', HOOK_SECRET).update(`${ts}.`).update(body).digest('hex');
  deliveries.push({ event: req.headers['x-rove-event'], valid: req.headers['x-rove-signature'] === expected, body: JSON.parse(body.toString()) });
  res.writeHead(204); res.end();
});

const dir = mkdtempSync(path.join(tmpdir(), 'rove-api-e2e-'));
await new Promise((r) => discord.listen(0, '127.0.0.1', r));
await new Promise((r) => receiver.listen(0, '127.0.0.1', r));
const port = 20000 + Math.floor(Math.random() * 20000);
const roveWeb = `http://127.0.0.1:${port}`;
const server = spawn(binary, [], {
  env: {
    ...process.env, PORT: String(port),
    ROVE_REPORTS_DIR: path.join(dir, 'reports'), ROVE_REPORTS_PASSWORD_SHA256: createHash('sha256').update('pw').digest('hex'),
    ROVE_WEB_DATA: path.join(dir, 'run'), ROVE_WEB_PROFILES: path.join(dir, 'profiles'),
    ROVE_DISCORD_BASE: `http://127.0.0.1:${discord.address().port}`,
    ROVE_PUBLIC_URL: roveWeb, ROVE_ORIGINS: roveWeb, ROVE_WORKER_BIN: worker, ROVE_PEER: '',
    // Only for this local test: the receiver is on 127.0.0.1 over http.
    ROVE_API_WEBHOOK_ALLOW_PRIVATE: '1',
  },
  stdio: ['ignore', 'pipe', 'pipe'],
});
let serverOut = '';
server.stdout.on('data', (d) => { serverOut += d; });
server.stderr.on('data', (d) => { serverOut += d; });
const stop = () => { try { server.kill('SIGINT'); } catch {} };
process.on('exit', stop);

const post = async (p, body, headers = {}) => (await fetch(`${roveWeb}${p}`, { method: 'POST', headers: { 'content-type': 'application/json', ...headers }, body: JSON.stringify(body) })).json();
let KEY = '';
async function api(method, p, body) {
  const r = await fetch(`${roveWeb}/api/v1${p}`, {
    method, headers: { authorization: `Bearer ${KEY}`, ...(body ? { 'content-type': 'application/json' } : {}) },
    body: body ? JSON.stringify(body) : undefined,
  });
  const text = await r.text();
  let data = null; try { data = JSON.parse(text); } catch {}
  return { status: r.status, data, text, headers: r.headers };
}

const t0 = Date.now();
try {
  await until(async () => (await fetch(`${roveWeb}/health`).catch(() => null))?.ok, 'rove-web started');

  // 1. Discord sign-in is set up; Ana opens Rove on the web and signs in.
  const login = await post('/api/reports/login', { password: 'pw' });
  await post('/api/reports/settings', { discord_client_id: '123456789012345678', discord_client_secret: 'secret-secret-secret-secret' }, { 'x-rove-reports': login.data.token });
  const sid = (await post('/api/session', {})).data.session;
  let hop = `${roveWeb}/api/discord/start?return=${encodeURIComponent(roveWeb + '/')}&n=${'n'.repeat(24)}`;
  let landed = '';
  for (let i = 0; i < 5 && !landed; i++) {
    const r = await fetch(hop, { redirect: 'manual' });
    const next = r.headers.get('location');
    if (!next) break;
    if (next.startsWith(roveWeb + '/#')) landed = next; else hop = next;
  }
  const discordToken = new URLSearchParams(landed.split('#')[1]).get('discord');
  ok(!!discordToken, 'signed in with Discord (stand-in OAuth)');
  ok((await post('/api/rpc/discord_link', { token: discordToken }, { 'x-rove-session': sid })).data?.linked, 'the web app linked its session');

  // 2. Settings → API keys: make one. It's shown once.
  const made = await post('/api/keys/create', { token: discordToken, name: 'e2e bot', scopes: ['read', 'control', 'execute', 'accounts'] });
  KEY = made.data?.key ?? '';
  ok(/^rove_[0-9a-f]{12}_[A-Za-z0-9_-]{43}$/.test(KEY), `key made: ${KEY.slice(0, 18)}…`);
  const listed = await post('/api/keys/list', { token: discordToken });
  ok(listed.data.keys.length === 1 && !JSON.stringify(listed).includes(KEY), 'Settings lists it without the key itself');

  // 3. Status and clients.
  const status = await api('GET', '/status');
  ok(status.status === 200 && status.data.session.active && status.data.user.discord_id === ANA, `status: session active, ${status.data?.session?.clients} clients`);
  ok((await api('GET', '/clients')).data.clients.length === 0, 'no clients yet');
  const noAuth = await fetch(`${roveWeb}/api/v1/clients`);
  ok(noAuth.status === 401 && (await noAuth.json()).error.code === 'unauthorized', 'no key: 401 unauthorized');

  // 4. The event stream.
  const events = [];
  const ws = new WebSocket(`${roveWeb.replace('http', 'ws')}/api/v1/events?token=${KEY}`);
  ws.onmessage = (m) => events.push(JSON.parse(m.data));
  await until(() => events.some((e) => e.type === 'session' && e.state === 'active'), 'event socket attached');
  ok(events[0]?.type === 'hello' && events[0].key.name === 'e2e bot', 'events: hello, then the session');

  // 5. Webhooks: register, test (signed), and later get job results.
  const hook = await api('POST', '/webhooks', { url: `http://127.0.0.1:${receiver.address().port}/rove`, secret: HOOK_SECRET, events: ['job', 'client'] });
  ok(hook.status === 201, `webhook registered (${hook.status})`);
  const test = await api('POST', `/webhooks/${hook.data.webhook.id}/test`);
  ok(test.data?.delivered === true, 'webhook test delivered');
  ok(deliveries[0]?.event === 'ping' && deliveries[0].valid, 'the ping is signed with the secret (HMAC-SHA256 of timestamp.body)');

  // 6. A sandbox through the API.
  const launch = await api('POST', '/clients', { sandbox: true });
  ok(launch.status === 202, `launch accepted (${launch.status}: ${launch.data?.batch ?? launch.text})`);
  const client = await until(async () => (await api('GET', '/clients')).data.clients.find((c) => c.state === 'ready'), 'sandbox ready', 30_000);
  ok(!!client, `client ${client?.id} is ready (${client?.status})`);
  const id = client?.id;
  ok(!!await until(() => events.some((e) => e.type === 'client' && e.client.id === id), 'the client event', 5_000), 'events: the client appeared');

  // 7. Run Luau.
  const run = await api('POST', '/execute', { source: "print('hello from the API')\nwarn('careful')\nreturn 1 + 1, 'two', nil, Vector3.new(1, 2, 3)", clients: 'all' });
  const c0 = run.data?.clients?.[0];
  ok(run.status === 200 && c0?.status === 'ok', `run: ${run.status} ${c0?.status}`);
  ok(JSON.stringify(c0?.values) === JSON.stringify([{ type: 'number', value: '2' }, { type: 'string', value: 'two' }, { type: 'nil', value: 'nil' }, { type: 'Vector3', value: '1, 2, 3' }]), `values: ${JSON.stringify(c0?.values)}`);
  const texts = (c0?.output ?? []).map((l) => `${l.level}:${l.text}`);
  ok(texts.includes('print:hello from the API') && texts.includes('warn:careful'), `output: ${JSON.stringify(texts)}`);
  ok(!run.text.includes('@@rove-api@@'), 'no result line in the output');

  const err = await api('POST', '/execute', { source: "print('before')\nlocal t = nil\nreturn t.x", clients: [id] });
  const e0 = err.data?.clients?.[0];
  ok(e0?.status === 'error' && /script:3:/.test(e0.error ?? ''), `runtime error with its line: ${e0?.error}`);
  const bad = await api('POST', '/execute', { source: 'return 1 +', clients: [id] });
  ok(bad.data?.clients?.[0]?.status === 'error' && /script:1:/.test(bad.data.clients[0].error ?? ''), `compile error with its line: ${bad.data?.clients?.[0]?.error}`);

  const slow = await api('POST', '/execute', { source: "task.wait(1.5)\nprint('waited')\nreturn 'late'", clients: [id], timeout: 0.3 });
  ok(slow.status === 202 && slow.data.state === 'running', `a yielding run answers 202 while running (${slow.status})`);
  const later = await until(async () => { const r = await api('GET', `/jobs/${slow.data.job}`); return r.status === 200 ? r.data : null; }, 'the yielding job', 15_000);
  ok(later?.clients?.[0]?.values?.[0]?.value === 'late' && later.clients[0].output.some((l) => l.text === 'waited'), 'GET /jobs/:id has its result and output');

  const asyncRun = await api('POST', '/execute', { source: 'return 7', clients: 'all', wait: false });
  ok(asyncRun.status === 202 && asyncRun.data.job.startsWith('job_'), 'wait: false answers at once with a job id');

  // 8. Events: output and job results arrived; webhooks got the jobs, signed.
  await until(() => events.some((e) => e.type === 'job' && e.job.job === asyncRun.data.job), 'the async job on the event stream');
  ok(events.some((e) => e.type === 'output' && e.lines.some((l) => l.text === 'hello from the API')), 'events: output lines, coalesced');
  ok(!JSON.stringify(events).includes('@@rove-api@@'), 'events: no result lines');
  await until(() => deliveries.filter((d) => d.event === 'job').length >= 4, 'job webhooks', 15_000);
  ok(deliveries.every((d) => d.valid), `${deliveries.length} webhook deliveries, all signed correctly`);

  // 9. Logs, paged; and the app's console never shows the result lines.
  const logs = await api('GET', `/logs?client=${id}&limit=1000`);
  ok(logs.data.lines.some((l) => l.text === 'hello from the API') && !logs.text.includes('@@rove-api@@'), `logs: ${logs.data.lines.length} lines, no result lines`);
  // Search, where the server has the console's log search (logs_search).
  const found = await api('GET', `/logs?q=${encodeURIComponent('hello from the API')}&limit=10`);
  if (found.status === 501) console.log('skip log search: not on this server');
  else ok(found.status === 200 && found.data.search && found.data.lines.some((l) => l.text === 'hello from the API'), `log search: ${found.data?.lines?.length} hits`);
  const page = await api('GET', `/logs?client=${id}&limit=2`);
  const rest = await api('GET', `/logs?client=${id}&after=${page.data.next}&limit=1000`);
  ok(page.data.more === true && rest.data.lines.every((l) => l.seq > page.data.next), 'paging with after');
  const consoleLines = (await post('/api/rpc/logs_get', { instance: id, limit: 5000 }, { 'x-rove-session': sid })).data;
  ok(!consoleLines.some((l) => l.text.includes('@@rove-api@@')), 'the web app console has no result lines');
  ok(consoleLines.some((l) => l.level === 'input' && l.text.startsWith('-- API: print(\'hello from the API\')')), 'the console shows each API run as "-- API: <first line>"');

  // 10. Accounts (none here) and scopes.
  ok((await api('GET', '/accounts')).data.accounts.length === 0, 'accounts: none in this session');

  // 11. Stop the client.
  const stopped = await api('POST', `/clients/${id}/stop`);
  ok(stopped.status === 200, 'stop accepted');
  await until(async () => (await api('GET', `/clients/${id}`)).data.client.state === 'ended', 'the client ended');
  // Client cards go out every 2 s once nothing is running.
  ok(!!await until(() => events.some((e) => e.type === 'client' && e.change === 'ended' && e.client.id === id), 'the ended event', 5_000), 'events: the client ended');

  // 12. Audit and revoke.
  const keyId = KEY.split('_')[1];
  const audit = await post('/api/keys/audit', { token: discordToken, id: keyId });
  ok(audit.data.entries.length > 10 && audit.data.entries.every((e) => Object.keys(e).sort().join() === 'e,ok,s,t'), `audit: ${audit.data.entries.length} entries, time/endpoint/status only`);
  await post('/api/keys/revoke', { token: discordToken, id: keyId });
  ok((await api('GET', '/status')).status === 401, 'revoked: 401 at once');
  await until(() => events.some((e) => e.type === 'closing'), 'the event socket closes on revoke', 10_000);
  ok(events.at(-1)?.type === 'closing' && events.at(-1).reason === 'revoked', 'events: closing (revoked)');
  ws.close();

  ok(!serverOut.includes(KEY.split('_')[2]), 'the key never appears in rove-web\'s own output');
} catch (e) {
  ok(false, `crashed: ${e.stack}`);
} finally {
  stop();
  discord.close(); receiver.close();
  setTimeout(() => rmSync(dir, { recursive: true, force: true }), 500);
}
console.log(`\n${failures ? `${failures} FAILED` : 'all passed'} in ${((Date.now() - t0) / 1000).toFixed(1)} s`);
setTimeout(() => process.exit(failures ? 1 : 0), 700);
