// End-to-end test of Rove's Discord bot against the real rove-web binary.
//
// A stand-in Discord (REST, OAuth, signed interactions and a gateway
// websocket) and a stand-in rove.wtf ask endpoint run in this process; rove-web
// runs as it would on the runner, pointed at them with ROVE_DISCORD_BASE and
// ROVE_AI_URL. Nothing here talks to the real Discord, rove.wtf or Roblox.
//
//   node desktop/web-server/tests/bot-e2e.mjs <path to rove-web> [<worker>]
//
// With a worker, Rove AI runs Luau in a real sandbox client.
import { spawn } from 'node:child_process';
import { createHash, generateKeyPairSync, sign, randomBytes } from 'node:crypto';
import { mkdtempSync, rmSync } from 'node:fs';
import http from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';

const [binary, worker] = process.argv.slice(2);
if (!binary) { console.error('usage: node bot-e2e.mjs <rove-web> [<worker>]'); process.exit(2); }

const APP_ID = '223456789012345678';
const ANA = '323456789012345678';
const BEN = '423456789012345678';
const GUILD = '623456789012345678';
const CHANNEL = '723456789012345678';
const DM = '823456789012345678';
const BOT_USER = '923456789012345678';
const BOT_TOKEN = 'MTEx.' + 'b'.repeat(60);
const { publicKey, privateKey } = generateKeyPairSync('ed25519');
const PUBLIC_HEX = publicKey.export({ format: 'der', type: 'spki' }).subarray(-32).toString('hex');

let failures = 0;
const ok = (cond, what) => { console.log(`${cond ? 'ok  ' : 'FAIL'} ${what}`); if (!cond) failures++; };
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(check, what, ms = 20_000) {
  const end = Date.now() + ms;
  while (Date.now() < end) { const v = await check(); if (v) return v; await sleep(100); }
  ok(false, `timed out: ${what}`);
  return null;
}

// ---------- the stand-in Discord ----------

const log = []; // every REST call: {method, path, body}
let limitedOnce = false;
let messageId = 1000000000000000000n;
const nextId = () => String(++messageId);
let gateway = null; // the connected gateway socket
const gatewayFrames = [];

function readBody(req) {
  return new Promise((resolve) => { const parts = []; req.on('data', (c) => parts.push(c)); req.on('end', () => resolve(Buffer.concat(parts))); });
}
const json = (res, status, value) => { res.writeHead(status, { 'content-type': 'application/json' }); res.end(JSON.stringify(value)); };

let roveWeb = ''; // rove-web's address, once started
const asked = []; // bodies the ask endpoint got

const discord = http.createServer(async (req, res) => {
  const url = new URL(req.url, 'http://x');
  const raw = await readBody(req);
  let body = null; try { body = raw.length ? JSON.parse(raw) : null; } catch { body = raw.toString(); }
  const p = url.pathname;
  // rove.wtf's ask endpoint, scripted: list clients, run Luau in a sandbox, answer.
  if (p === '/api/rove') return askEndpoint(req, res, body);
  log.push({ method: req.method, path: p, body });
  // OAuth sign-in: Discord sends the browser straight back with a code.
  if (p === '/oauth2/authorize') {
    const back = new URL(url.searchParams.get('redirect_uri'));
    back.searchParams.set('code', 'code-' + randomBytes(4).toString('hex'));
    back.searchParams.set('state', url.searchParams.get('state'));
    res.writeHead(302, { location: back.toString() }); return res.end();
  }
  if (p === '/api/oauth2/token') return json(res, 200, { access_token: 'access', token_type: 'Bearer' });
  if (p === '/api/users/@me') return json(res, 200, { id: ANA, username: 'ana', global_name: 'Ana' });
  if (!p.startsWith('/api/v10/')) return json(res, 404, {});
  const v = p.slice('/api/v10'.length);
  if (v === '/applications/@me' && req.method === 'GET') return json(res, 200, { id: APP_ID, verify_key: PUBLIC_HEX, name: 'Rove', bot: { username: 'Rove' } });
  if (v === '/applications/@me' && req.method === 'PATCH') {
    // Like Discord: check the address answers a signed PING and refuses a bad one.
    const target = body.interactions_endpoint_url;
    const good = await interaction({ type: 1 }, target);
    const bad = await fetch(target, { method: 'POST', headers: { 'content-type': 'application/json', 'x-signature-ed25519': '00'.repeat(64), 'x-signature-timestamp': '1' }, body: '{"type":1}' });
    if (good.status !== 200 || (await good.json()).type !== 1 || bad.status !== 401) return json(res, 400, { message: 'interactions_endpoint_url could not be verified' });
    return json(res, 200, { id: APP_ID });
  }
  if (v === `/applications/${APP_ID}/commands` && req.method === 'PUT') return json(res, 200, body);
  if (v === '/gateway/bot') return json(res, 200, { url: `ws://127.0.0.1:${discord.address().port}/gateway` });
  if (v === '/users/@me/channels') return json(res, 200, { id: DM });
  // Webhooks: an "expired" interaction token is refused like Discord does after 15 minutes.
  if (v.startsWith('/webhooks/')) {
    if (v.includes('/expired')) return json(res, 401, { message: 'Invalid Webhook Token', code: 50027 });
    return json(res, 200, { id: nextId(), channel_id: CHANNEL });
  }
  if (/^\/channels\/\d+\/messages$/.test(v) && req.method === 'POST') {
    // The first channel message is rate limited once, as Discord might.
    if (!limitedOnce) { limitedOnce = true; return json(res, 429, { message: 'You are being rate limited.', retry_after: 0.3, global: false }); }
    return json(res, 200, { id: nextId(), channel_id: v.split('/')[2] });
  }
  if (/^\/channels\/\d+\/messages\/\d+$/.test(v)) return json(res, 200, { id: v.split('/')[4] });
  return json(res, 200, {});
});

// The gateway: a minimal websocket server, enough for Discord's protocol.
discord.on('upgrade', (req, socket) => {
  const accept = createHash('sha1').update(req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
  socket.write(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n\r\n`);
  const send = (value) => {
    const data = Buffer.from(JSON.stringify(value));
    const head = data.length < 126 ? Buffer.from([0x81, data.length]) : data.length < 65536 ? Buffer.from([0x81, 126, data.length >> 8, data.length & 255]) : null;
    socket.write(Buffer.concat([head, data]));
  };
  let buffer = Buffer.alloc(0);
  socket.on('data', (chunk) => {
    buffer = Buffer.concat([buffer, chunk]);
    while (buffer.length >= 2) {
      const opcode = buffer[0] & 15; let len = buffer[1] & 127; let at = 2;
      if (len === 126) { len = buffer.readUInt16BE(2); at = 4; } else if (len === 127) { len = Number(buffer.readBigUInt64BE(2)); at = 10; }
      if (buffer.length < at + 4 + len) return;
      const mask = buffer.subarray(at, at + 4); const payload = Buffer.from(buffer.subarray(at + 4, at + 4 + len));
      for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i % 4];
      buffer = buffer.subarray(at + 4 + len);
      if (opcode === 8) { socket.end(); return; }
      if (opcode !== 1) continue;
      const frame = JSON.parse(payload.toString());
      gatewayFrames.push(frame);
      if (frame.op === 1) send({ op: 11 });
      if (frame.op === 2) {
        send({ op: 0, s: 1, t: 'READY', d: { session_id: 'sess-e2e', resume_gateway_url: `ws://127.0.0.1:${discord.address().port}/gateway`, user: { id: BOT_USER, username: 'Rove' }, guilds: [{ id: GUILD, unavailable: true }] } });
        send({ op: 0, s: 2, t: 'GUILD_CREATE', d: { id: GUILD, system_channel_id: CHANNEL } });
        gateway = { send, seq: 2 };
      }
    }
  });
  send({ op: 10, d: { heartbeat_interval: 2000 } });
  socket.on('close', () => { gateway = null; });
  socket.on('error', () => {});
});

// ---------- the stand-in rove.wtf ----------

async function askEndpoint(req, res, body) {
  asked.push(body);
  // Like rove.wtf: whose question is it? rove-web vouches for its sign-in.
  const who = await (await fetch(`${roveWeb}/api/discord/me`, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ token: body.discord }) })).json();
  if (!who.ok) return json(res, 403, { error: 'Sign in with Discord.' });
  const last = body.messages.at(-1);
  const results = Array.isArray(last.content) ? last.content.filter((b) => b.type === 'tool_result') : [];
  const tool = (id, name, input) => json(res, 200, { content: [{ type: 'text', text: 'On it.' }, { type: 'tool_use', id, name, input }], stop_reason: 'tool_use' });
  if (typeof last.content === 'string') return tool('t1', 'list_clients', {});
  if (results[0]?.tool_use_id === 't1' && worker) return tool('t2', 'run_in_sandbox', { source: 'print("hello from the e2e sandbox", 6 * 7)', wait_seconds: 8 });
  const said = results.map((r) => r.content).join(' ');
  const answer = said.includes('hello from the e2e sandbox') ? 'The sandbox printed **hello from the e2e sandbox 42**.' : `Done. ${said.slice(0, 120)}`;
  return json(res, 200, { content: [{ type: 'text', text: answer }], stop_reason: 'end_turn', model: 'stand-in' });
}

// ---------- signing interactions like Discord ----------

function interaction(value, to = `${roveWeb}/api/discord/interactions`) {
  const text = JSON.stringify(value);
  const ts = String(Math.floor(Date.now() / 1000));
  const signature = sign(null, Buffer.from(ts + text), privateKey).toString('hex');
  return fetch(to, { method: 'POST', headers: { 'content-type': 'application/json', 'x-signature-ed25519': signature, 'x-signature-timestamp': ts }, body: text });
}
const member = (id) => ({ user: { id, username: id === ANA ? 'ana' : 'ben', global_name: id === ANA ? 'Ana' : 'Ben' }, permissions: '0' });
const slash = (id, name, options = [], token = 'tok-' + randomBytes(6).toString('hex')) =>
  ({ type: 2, id: nextId(), application_id: APP_ID, token, guild_id: GUILD, channel_id: CHANNEL, member: member(id), data: { name, options } });

// ---------- the run ----------

const dir = mkdtempSync(path.join(tmpdir(), 'rove-bot-e2e-'));
let sid = '';
await new Promise((r) => discord.listen(0, '127.0.0.1', r));
const port = 20000 + Math.floor(Math.random() * 20000);
roveWeb = `http://127.0.0.1:${port}`;
const server = spawn(binary, [], {
  env: {
    ...process.env, PORT: String(port),
    ROVE_REPORTS_DIR: path.join(dir, 'reports'), ROVE_REPORTS_PASSWORD_SHA256: createHash('sha256').update('pw').digest('hex'),
    ROVE_WEB_DATA: path.join(dir, 'run'), ROVE_WEB_PROFILES: path.join(dir, 'profiles'),
    ROVE_DISCORD_BASE: `http://127.0.0.1:${discord.address().port}`, ROVE_AI_URL: `http://127.0.0.1:${discord.address().port}/api/rove`,
    ROVE_PUBLIC_URL: roveWeb, ROVE_ORIGINS: roveWeb, ROVE_SITE_URL: 'https://play.rove.wtf',
    ROVE_WORKER_BIN: worker || '/nonexistent', ROVE_PEER: '',
  },
  stdio: ['ignore', 'pipe', 'pipe'],
});
let serverOut = '';
server.stdout.on('data', (d) => { serverOut += d; });
server.stderr.on('data', (d) => { serverOut += d; });
const stop = () => { try { server.kill('SIGINT'); } catch {} };
process.on('exit', stop);

try {
  await until(async () => (await fetch(`${roveWeb}/health`).catch(() => null))?.ok, 'rove-web started');
  const post = async (p, body, headers = {}) => (await fetch(`${roveWeb}${p}`, { method: 'POST', headers: { 'content-type': 'application/json', ...headers }, body: JSON.stringify(body) })).json();

  // 1. The owner signs in on the reports page, sets Discord sign-in up and pastes the bot token.
  const login = await post('/api/reports/login', { password: 'pw' });
  const owner = { 'x-rove-reports': login.data.token };
  const settings = await post('/api/reports/settings', { discord_client_id: '123456789012345678', discord_client_secret: 'secret-secret-secret-secret', admin_ids: [BEN] }, owner);
  ok(settings.ok, 'Discord sign-in saved');
  const saved = await post('/api/reports/bot', { bot_token: BOT_TOKEN }, owner);
  ok(saved.ok && saved.data.bot.set && saved.data.bot.endpoint_set, 'bot token saved; commands registered; interactions address verified with a signed PING');
  ok(!JSON.stringify(saved).includes(BOT_TOKEN), 'the token never comes back');
  ok(saved.data.bot.invite.includes('permissions=274878024704') && saved.data.bot.user_install.includes('integration_type=1'), 'invite links with the right permissions');
  const registered = log.find((l) => l.method === 'PUT' && l.path.endsWith('/commands'));
  const names = registered.body.map((c) => c.name);
  ok(['ask', 'clients', 'join', 'run', 'chat', 'status', 'alerts', 'settings', 'schedule', 'help', 'report', 'tickets', 'setup', 'admin'].every((n) => names.includes(n)), `commands registered: ${names.join(', ')}`);

  // 2. Ana opens Rove on the web and signs in with Discord: her session is linked.
  const session = await post('/api/session', {});
  sid = session.data.session;
  const nonce = 'n'.repeat(24);
  let hop = `${roveWeb}/api/discord/start?return=${encodeURIComponent(roveWeb + '/')}&n=${nonce}`;
  let landed = '';
  for (let i = 0; i < 5 && !landed; i++) {
    const r = await fetch(hop, { redirect: 'manual' });
    const next = r.headers.get('location');
    if (!next) break;
    if (next.startsWith(roveWeb + '/#')) landed = next; else hop = next;
  }
  const token = new URLSearchParams(landed.split('#')[1]).get('discord');
  ok(!!token, 'signed in with Discord through the stand-in OAuth');
  const linked = await post('/api/rpc/discord_link', { token }, { 'x-rove-session': sid });
  ok(linked.ok && linked.data.linked, 'the web app linked the session to Ana');

  // 3. Signatures: a forged call is refused.
  const forged = await fetch(`${roveWeb}/api/discord/interactions`, { method: 'POST', headers: { 'content-type': 'application/json', 'x-signature-ed25519': '11'.repeat(64), 'x-signature-timestamp': '1' }, body: JSON.stringify(slash(ANA, 'clients')) });
  ok(forged.status === 401, 'a call with a bad signature gets 401');

  // 4. /status and /clients answer at once, privately.
  const status = await (await interaction(slash(ANA, 'status'))).json();
  ok(status.type === 4 && status.data.flags === 64 && JSON.stringify(status).includes('Linked'), '/status shows Rove and that Ana is linked');
  const clients = await (await interaction(slash(ANA, 'clients'))).json();
  ok(clients.type === 4 && clients.data.embeds[0].title.startsWith('Your clients'), '/clients shows her clients card');
  const benClients = await (await interaction(slash(BEN, 'clients'))).json();
  ok(JSON.stringify(benClients).includes('Link your Rove first'), 'Ben (not linked) gets the link button, not Ana\'s clients');

  // 5. /ask: a deferred reply, edited as Rove AI works, ending with the answer.
  const askToken = 'tok-ask-' + randomBytes(4).toString('hex');
  const ack = await (await interaction(slash(ANA, 'ask', [{ name: 'prompt', type: 3, value: 'run something in a sandbox and tell me what it printed' }], askToken))).json();
  ok(ack.type === 5 && ack.data.flags === 64, '/ask answers with a deferred private reply');
  const edits = () => log.filter((l) => l.path === `/api/v10/webhooks/${APP_ID}/${askToken}/messages/@original`);
  const final = await until(() => edits().find((e) => e.body.embeds?.[0]?.title === 'Rove AI'), 'the final answer', 60_000);
  ok(edits().some((e) => e.body.embeds?.[0]?.title === 'Rove AI · working'), 'the reply was edited while working (steps, Stop)');
  ok(edits().some((e) => JSON.stringify(e.body).includes('List clients')), 'a step line names the tool');
  if (final) {
    const text = final.body.embeds[0].description;
    ok(worker ? text.includes('hello from the e2e sandbox 42') : text.includes('Done.'), `final answer: ${text.split('\n').pop().slice(0, 100)}`);
  }
  const first = asked[0];
  ok(first.surface === 'discord' && typeof first.discord === 'string', 'rove.wtf got the question as Discord, with the bot\'s sign-in for Ana');
  const toolResult = asked.flatMap((a) => a.messages).flatMap((m) => (Array.isArray(m.content) ? m.content : [])).find((b) => b.type === 'tool_result');
  ok(!!toolResult && !JSON.stringify(asked).includes('WARNING'), 'tool results went back to rove.wtf, no cookie anywhere');

  // 6. A mention through the gateway: answered as a reply in the channel, then edited to the answer.
  await until(() => gateway, 'the leader connected to the gateway');
  ok(gatewayFrames.find((f) => f.op === 2)?.d.intents === (1 | 512 | 4096), 'identified with GUILDS, GUILD_MESSAGES and DIRECT_MESSAGES only');
  const mention = nextId();
  gateway.send({ op: 0, s: ++gateway.seq, t: 'MESSAGE_CREATE', d: { id: mention, guild_id: GUILD, channel_id: CHANNEL, content: `<@${BOT_USER}> what is running?`, author: { id: ANA, username: 'ana' }, mentions: [{ id: BOT_USER }] } });
  const reply = await until(() => log.find((l) => l.method === 'POST' && l.path === `/api/v10/channels/${CHANNEL}/messages` && l.body?.message_reference?.message_id === mention), 'the mention got a reply', 20_000);
  ok(!!reply, 'a mention is answered as a reply in the channel (after waiting out a 429)');
  ok(limitedOnce, 'the 429 was waited out');
  const mentionDone = await until(() => log.find((l) => l.method === 'PATCH' && l.path.startsWith(`/api/v10/channels/${CHANNEL}/messages/`) && l.body?.embeds?.[0]?.title === 'Rove AI'), 'the mention got its answer', 60_000);
  ok(!!mentionDone, 'the reply was edited to the final answer');
  // A plain message without a mention is ignored.
  const before = log.length;
  gateway.send({ op: 0, s: ++gateway.seq, t: 'MESSAGE_CREATE', d: { id: nextId(), guild_id: GUILD, channel_id: CHANNEL, content: 'just chatting', author: { id: ANA }, mentions: [] } });
  await sleep(800);
  ok(!log.slice(before).some((l) => l.path.includes('/messages')), 'a message without a mention is ignored');

  // 7. An interaction whose token expired: the answer comes as the bot's own message.
  const expired = slash(ANA, 'ask', [{ name: 'prompt', type: 3, value: 'hi again' }, { name: 'private', type: 5, value: false }], 'expired-' + randomBytes(4).toString('hex'));
  await interaction(expired);
  const fallback = await until(() => log.find((l) => l.method === 'POST' && l.path === `/api/v10/channels/${CHANNEL}/messages` && JSON.stringify(l.body).includes('Rove AI')), 'the expired-token fallback', 60_000);
  ok(!!fallback, 'with the interaction token refused, the answer went to the channel as the bot\'s message');

  // 8. Admin gating, help pages, settings.
  const adminByAna = await (await interaction(slash(ANA, 'admin', [{ type: 1, name: 'stats' }]))).json();
  ok(JSON.stringify(adminByAna).includes("Only Rove's admins"), '/admin refused for a non-admin');
  const adminByBen = await (await interaction(slash(BEN, 'admin', [{ type: 1, name: 'stats' }]))).json();
  ok(JSON.stringify(adminByBen).includes('Linked accounts:** 1'), '/admin stats for a listed admin');
  const help = await (await interaction(slash(ANA, 'help'))).json();
  ok(help.data.embeds[0].footer.text.startsWith('Page 1 of'), '/help has pages');
  const alertsOn = await (await interaction(slash(ANA, 'alerts', [{ name: 'on', type: 5, value: true }]))).json();
  ok(JSON.stringify(alertsOn).includes('Alerts are on'), '/alerts on');

  // 9. Nothing internal ever reached Discord.
  // (Only what people see: the OAuth exchange and the interactions address
  // registration carry rove-web's own callback address to Discord by design.)
  const shown = JSON.stringify(log.filter((l) => l.path.includes('/messages') || l.path.includes('/webhooks/')));
  ok(shown.length > 1000 && !shown.includes(dir) && !shown.includes('127.0.0.1') && !shown.includes(BOT_TOKEN) && !shown.includes('/home/'), 'no paths, local addresses or the token in any message');
  const finalText = final?.body.embeds[0].description ?? '';
  ok(!worker || finalText.includes('hello from the e2e sandbox 42'), 'the answer carries what the real sandbox printed');
} finally {
  if (sid) await fetch(`${roveWeb}/api/rpc/instances_stop_all`, { method: 'POST', headers: { 'content-type': 'application/json', 'x-rove-session': sid }, body: '{}' }).catch(() => {});
  stop();
  discord.close();
  await sleep(300);
  rmSync(dir, { recursive: true, force: true });
}
if (failures) console.log(serverOut.split('\n').slice(-30).join('\n'));
console.log(failures ? `\n${failures} failed` : '\nall passed');
process.exit(failures ? 1 : 0);
