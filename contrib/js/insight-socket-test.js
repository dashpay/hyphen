// Copyright (c) 2026-present, The Dash Core developers
// SPDX-License-Identifier: MIT
// See the accompanying file LICENSE or https://opensource.org/license/MIT

// The test of hyphend's socket.io endpoint with the real client.
//
// An unmodified socket.io-client 2.x connects three times, once per way a
// client can connect (long polling only, a websocket only, and the default:
// polling upgraded to a websocket), subscribes as the Insight UI does and
// checks what it hears against the transactions recorded from the live
// Insight service. A few plain HTTP requests check the handshake and the
// error answers byte for byte.
//
// The server is the test `serve_for_a_real_client` of the daemon
// (pkgs/daemon/src/insight/socket/harness.rs), which replays the recording.
//
// Usage: npm install socket.io-client@2
//        node insight-socket-test.js <url> <mainnet-socket-inv.json>

'use strict';

const fs = require('fs');
const http = require('http');
const io = require('socket.io-client');

const [url, fixtureFile] = process.argv.slice(2);
if (!url || !fixtureFile) {
  console.error('usage: node insight-socket-test.js <url> <fixtures.json>');
  process.exit(2);
}
const base = new URL(url);
const fixtures = JSON.parse(fs.readFileSync(fixtureFile, 'utf8')).transactions;
const byTxid = new Map(fixtures.map((entry) => [JSON.parse(entry.tx).txid, entry]));
// The first paid address of every recorded transaction.
const addresses = fixtures
  .map((entry) => Object.keys(JSON.parse(entry.tx).vout[0] || {})[0])
  .filter(Boolean);
// The tip the test server's index holds.
const TIP_HASH = '0000000000000001f9e549ab8c569295404b4f712d772db809d1a8cfdf669a55';

const LISTEN_MS = 34000; // longer than one ping interval (25 s)
const QUIET_MS = 8000;

let failed = 0;
function check(name, ok, detail) {
  if (!ok) failed += 1;
  console.log((ok ? 'ok    ' : 'FAIL  ') + name + (ok || detail === undefined ? '' : '\n        ' + detail));
}
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function request(method, path, options = {}) {
  return new Promise((resolve, reject) => {
    const req = http.request(
      { host: base.hostname, port: base.port, method, path, headers: options.headers || {}, agent: false },
      (res) => {
        const chunks = [];
        res.on('data', (chunk) => chunks.push(chunk));
        res.on('end', () => resolve({ status: res.statusCode, headers: res.headers, body: Buffer.concat(chunks) }));
      }
    );
    req.on('error', reject);
    req.end(options.body);
  });
}

async function waitForServer() {
  const deadline = Date.now() + 20 * 60 * 1000;
  for (;;) {
    try {
      await request('GET', '/socket.io/');
      return;
    } catch (error) {
      if (Date.now() > deadline) throw new Error('the server never came up: ' + error.message);
      await sleep(2000);
    }
  }
}

// Plain requests, compared with what the live service answered.
async function plainRequests() {
  const endpoint = '/socket.io/?EIO=3&transport=polling';
  const handshake = await request('GET', endpoint + '&t=Test0001');
  const body = handshake.body.toString();
  const shape = /^97:0\{"sid":"([\w-]{20})","upgrades":\["websocket"\],"pingInterval":25000,"pingTimeout":20000\}2:40$/;
  const sid = (shape.exec(body) || [])[1];
  check('handshake: status 200', handshake.status === 200, handshake.status);
  check('handshake: body is the live service\'s but for the session id', !!sid, body);
  check('handshake: text/plain; charset=UTF-8', handshake.headers['content-type'] === 'text/plain; charset=UTF-8', handshake.headers['content-type']);
  check('handshake: any origin allowed', handshake.headers['access-control-allow-origin'] === '*');
  check(
    'handshake: io cookie',
    String(handshake.headers['set-cookie']) === 'io=' + sid + '; Path=/; HttpOnly; SameSite=Strict',
    String(handshake.headers['set-cookie'])
  );

  const session = endpoint + '&sid=' + sid;
  const text = { 'Content-Type': 'text/plain;charset=UTF-8' };
  const ping = await request('POST', session, { headers: text, body: '1:2' });
  check('ping: "ok" as text/html', ping.status === 200 && ping.body.toString() === 'ok' && ping.headers['content-type'] === 'text/html', ping.body.toString());
  const pong = await request('GET', session);
  check('pong: "1:3"', pong.body.toString() === '1:3', pong.body.toString());
  const close = await request('POST', session, { headers: text, body: '1:1' });
  check('close: "ok"', close.body.toString() === 'ok');
  const gone = await request('GET', session);
  check(
    'closed session: 400 {"code":1,"message":"Session ID unknown"}',
    gone.status === 400 && gone.body.toString() === '{"code":1,"message":"Session ID unknown"}' && gone.headers['content-type'] === 'application/json',
    gone.status + ' ' + gone.body.toString()
  );
  const unknown = await request('GET', '/socket.io/');
  check('no transport: 400 {"code":0,"message":"Transport unknown"}', unknown.status === 400 && unknown.body.toString() === '{"code":0,"message":"Transport unknown"}', unknown.body.toString());

  const origin = await request('GET', endpoint, { headers: { Origin: 'https://insight.example' } });
  check(
    'origin: echoed with credentials',
    origin.headers['access-control-allow-origin'] === 'https://insight.example' && origin.headers['access-control-allow-credentials'] === 'true'
  );

  const script = await request('GET', '/socket.io/socket.io.js');
  const packaged = fs.readFileSync(require.resolve('socket.io-client/dist/socket.io.js'));
  check('client script: the file of the installed socket.io-client', script.status === 200 && script.body.equals(packaged), script.status + ' ' + script.body.length + ' bytes');
  check('client script: entity tag', script.headers.etag === '"' + require('socket.io-client/package.json').version + '"', script.headers.etag);
  const cached = await request('GET', '/socket.io/socket.io.js', { headers: { 'If-None-Match': script.headers.etag } });
  check('client script: 304 for the same tag', cached.status === 304, cached.status);
}

// One connection of the real client.
function connection(name, transports) {
  return new Promise((resolve) => {
    const options = { reconnection: false };
    if (transports) options.transports = transports;
    const socket = io(url, options);
    const log = [];
    const acks = [];
    let pongs = 0;
    let disconnected = null;
    let quietFrom = null;
    let lateEvents = 0;

    for (const event of ['tx', 'txlock', 'block', 'dashd/rawtransaction', 'dashd/transactionlock', 'dashd/hashblock', 'dashd/addresstxid', 'status']) {
      socket.on(event, (arg) => {
        if (quietFrom !== null && Date.now() > quietFrom + 500) lateEvents += 1;
        log.push({ event, arg });
      });
    }
    socket.io.engine.on('pong', () => (pongs += 1));
    socket.on('disconnect', (reason) => (disconnected = reason));
    socket.on('connect_error', (error) => (disconnected = 'connect_error: ' + error));

    // As the Insight UI's wrapper emits: every call asks for an acknowledgement.
    function emit(...args) {
      const label = JSON.stringify(args);
      socket.emit(...args, (...answer) => acks.push({ label, answer }));
    }

    socket.on('connect', () => {
      emit('subscribe', 'inv');
      emit('subscribe', 'sync');
      emit('subscribe', 'dashd/rawtransaction');
      emit('subscribe', 'dashd/transactionlock');
      emit('subscribe', 'dashd/hashblock');
      emit('subscribe', 'dashd/addresstxid', addresses);
      emit('message', { method: 'getBestBlockHash', params: [] });
      emit('message', { method: 'noSuchMethod', params: [] });
    });

    setTimeout(() => {
      const transport = socket.io.engine.transport.name;
      const heard = log.slice();
      for (const room of ['inv', 'dashd/rawtransaction', 'dashd/transactionlock', 'dashd/hashblock']) emit('unsubscribe', room);
      emit('unsubscribe', 'dashd/addresstxid', addresses);
      quietFrom = Date.now();
      setTimeout(() => {
        // Read before closing: closing is a disconnect too.
        const stillConnected = socket.connected;
        const dropped = disconnected;
        socket.close();
        resolve({ name, transport, heard, acks, pongs, disconnected: dropped, stillConnected, lateEvents });
      }, QUIET_MS);
    }, LISTEN_MS);
  });
}

function judge(report, expectedTransport) {
  const { name, heard } = report;
  const of = (event) => heard.filter((entry) => entry.event === event).map((entry) => entry.arg);
  const label = (text) => name + ': ' + text;

  check(label('stayed connected past a ping interval (' + report.pongs + ' pong)'), report.stillConnected && report.disconnected === null && report.pongs >= 1, 'disconnected: ' + report.disconnected);
  check(label('transport is ' + expectedTransport), report.transport === expectedTransport, report.transport);

  const txs = of('tx');
  check(label('heard ' + txs.length + ' tx events'), txs.length >= 8);
  const wrongTx = txs.filter((tx) => !byTxid.has(tx.txid) || JSON.stringify(tx) !== byTxid.get(tx.txid).tx);
  check(label('every tx payload is the recorded one, to the byte'), wrongTx.length === 0, JSON.stringify(wrongTx[0]));

  const raws = of('dashd/rawtransaction');
  const expectedRaws = txs.map((tx) => (byTxid.get(tx.txid) || {}).raw);
  check(label('dashd/rawtransaction carries the raw bytes of each, in order'), JSON.stringify(raws) === JSON.stringify(expectedRaws), raws.length + ' raw for ' + txs.length + ' tx');

  const locks = of('txlock');
  const wrongLock = locks.filter((tx) => !byTxid.has(tx.txid) || JSON.stringify(tx) !== byTxid.get(tx.txid).txlock);
  check(label('heard ' + locks.length + ' txlock events, each the recorded payload'), locks.length >= 5 && wrongLock.length === 0, JSON.stringify(wrongLock[0]));
  const lockRaws = of('dashd/transactionlock');
  check(label('dashd/transactionlock carries the raw bytes of each lock'), JSON.stringify(lockRaws) === JSON.stringify(locks.map((tx) => (byTxid.get(tx.txid) || {}).raw)));

  const blocks = of('block');
  check(label('heard ' + blocks.length + ' block events with a hash'), blocks.length >= 2 && blocks.every((hash) => /^[0-9a-f]{64}$/.test(hash)), JSON.stringify(blocks));
  check(label('dashd/hashblock carries the same hashes'), JSON.stringify(of('dashd/hashblock')) === JSON.stringify(blocks));

  const notices = of('dashd/addresstxid');
  const expectedNotices = txs
    .map((tx) => ({ address: Object.keys(tx.vout[0] || {})[0], txid: tx.txid }))
    .filter((notice) => notice.address);
  const missing = expectedNotices.filter((want) => !notices.some((got) => JSON.stringify(got) === JSON.stringify(want)));
  check(label('dashd/addresstxid names address and txid for every subscribed address (' + notices.length + ')'), expectedNotices.length > 0 && missing.length === 0, JSON.stringify(missing[0]));

  // For one transaction: tx, then the raw bytes, then the addresses.
  const first = txs[0] ? txs[0].txid : null;
  const order = heard
    .filter((entry) => (entry.event === 'tx' && entry.arg.txid === first) || (entry.event === 'dashd/rawtransaction' && entry.arg === (byTxid.get(first) || {}).raw) || (entry.event === 'dashd/addresstxid' && entry.arg.txid === first))
    .map((entry) => entry.event);
  check(label('events of one transaction come in Insight\'s order'), order[0] === 'tx' && order[1] === 'dashd/rawtransaction' && order[2] === 'dashd/addresstxid', order.join(', '));

  check(label('the room "sync" and the event "status" do not exist'), of('status').length === 0);

  const answered = report.acks.map((ack) => ack.label + ' -> ' + JSON.stringify(ack.answer));
  const want = [
    '["message",{"method":"getBestBlockHash","params":[]}] -> [{"result":"' + TIP_HASH + '"}]',
    '["message",{"method":"noSuchMethod","params":[]}] -> [{"error":{"message":"Method Not Found"}}]',
  ];
  check(label('the two remote calls are acknowledged, nothing else is'), JSON.stringify(answered.slice().sort()) === JSON.stringify(want.slice().sort()), answered.join(' | '));

  check(label('nothing arrives after unsubscribe'), report.lateEvents === 0, report.lateEvents + ' events');
}

(async () => {
  await waitForServer();
  await plainRequests();
  const reports = await Promise.all([
    connection('polling', ['polling']),
    connection('websocket', ['websocket']),
    connection('upgrade', null),
  ]);
  judge(reports[0], 'polling');
  judge(reports[1], 'websocket');
  judge(reports[2], 'websocket');
  console.log(failed === 0 ? 'ALL CHECKS PASSED' : failed + ' CHECK(S) FAILED');
  process.exit(failed === 0 ? 0 : 1);
})().catch((error) => {
  console.error(error);
  process.exit(1);
});
