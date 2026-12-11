/*!
 * Copyright (c) 2026-present, The Dash Core developers
 * SPDX-License-Identifier: MIT
 * See the accompanying file LICENSE or https://opensource.org/license/MIT
 */

// Tests of the transaction relay. Run with: node --test contrib/deploy/broadcast/
//
// The relay is driven over HTTP against stand-ins for DAPI that answer in
// gRPC-Web. Where a comment says "recorded", the stand-in's answer is what a
// mainnet evonode answered through DAPI on 2026-12-09, and the expected body
// is what insight.dash.org answered to the same transaction the same minute.

"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const http = require("node:http");
const path = require("node:path");
const { after, test } = require("node:test");

const { createServer, dapiAddresses, frame, insightError, transactionId, varint } = require("./broadcast.js");

// A mainnet transaction, mined in block 1200000, as Insight's /rawtx gave it.
const TXID = "701091d5d70bfaab1c5ab855e1e96ce98b5b534d755a1540ec517bf9708fd265";
const RAWTX = fs.readFileSync(path.join(__dirname, "testdata", `mainnet-${TXID.slice(0, 8)}.hex`), "utf8").trim();

/** @type {http.Server[]} */
const servers = [];
after(() => {
  for (const server of servers) {
    server.close();
    server.closeAllConnections();
  }
});

/**
 * @param {http.Server} server
 * @returns {Promise<string>}
 */
function listen(server) {
  servers.push(server);
  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      const address = server.address();
      resolve(`http://127.0.0.1:${typeof address === "object" && address !== null ? address.port : 0}`);
    });
  });
}

/**
 * A stand-in for one DAPI address. `answer` writes the response; the
 * transactions it was sent are kept in `seen`.
 *
 * @param {(res: http.ServerResponse) => void} answer
 * @returns {Promise<{url: string, seen: Buffer[]}>}
 */
async function dapi(answer) {
  /** @type {Buffer[]} */
  const seen = [];
  const server = http.createServer((req, res) => {
    const chunks = [];
    req.on("data", (chunk) => chunks.push(chunk));
    req.on("end", () => {
      assert.equal(req.url, "/org.dash.platform.dapi.v0.Core/broadcastTransaction");
      assert.equal(req.headers["content-type"], "application/grpc-web+proto");
      // One frame holding `bytes transaction = 1`.
      const body = Buffer.concat(chunks);
      const message = body.subarray(5);
      assert.equal(body.readUInt32BE(1), message.length);
      assert.equal(message[0], 0x0a);
      const length = varint(message.length - 3).length === 2 ? message.length - 3 : message.length - 2;
      seen.push(message.subarray(message.length - length));
      answer(res);
    });
  });
  return { url: await listen(server), seen };
}

/**
 * A gRPC-Web answer whose trailers come as the last frame of the body, the
 * way the evonodes' gateway sends them.
 *
 * @param {string} trailers
 * @param {Buffer} [message]
 * @returns {(res: http.ServerResponse) => void}
 */
function grpcWeb(trailers, message) {
  return (res) => {
    res.writeHead(200, { "Content-Type": "application/grpc-web+proto" });
    if (message !== undefined) {
      res.write(frame(0, message));
    }
    res.end(frame(0x80, Buffer.from(trailers)));
  };
}

/** DAPI taking a transaction: `BroadcastTransactionResponse { transaction_id }`. */
function taken(txid = TXID) {
  const id = Buffer.from(txid);
  return grpcWeb("grpc-status:0\r\n", Buffer.concat([Buffer.from([0x0a]), varint(id.length), id]));
}

/**
 * Start a relay over the given DAPI addresses and POST one body to it.
 *
 * @param {string[]} addresses
 * @param {string} body
 * @param {{type?: string, path?: string, method?: string}} [options]
 */
async function send(addresses, body, options = {}) {
  const relay = await listen(createServer(addresses));
  const method = options.method ?? "POST";
  const response = await fetch(relay + (options.path ?? "/insight-api/tx/send"), {
    method,
    headers: { "Content-Type": options.type ?? "application/x-www-form-urlencoded" },
    body: method === "POST" ? body : undefined,
  });
  return {
    status: response.status,
    type: response.headers.get("content-type"),
    cors: response.headers.get("access-control-allow-origin"),
    body: await response.text(),
  };
}

test("a transaction DAPI takes is answered with its id", async () => {
  const node = await dapi(taken());
  for (const [body, type] of [
    [`rawtx=${RAWTX}`, "application/x-www-form-urlencoded"],
    [JSON.stringify({ rawtx: RAWTX }), "application/json"],
    [JSON.stringify({ rawtx: RAWTX.toUpperCase() }), "application/json; charset=utf-8"],
  ]) {
    const answer = await send([node.url], body, { type });
    assert.equal(answer.status, 200);
    assert.equal(answer.type, "application/json; charset=utf-8");
    assert.equal(answer.cors, "*");
    assert.equal(answer.body, `{"txid":"${TXID}"}`);
  }
  assert.equal(node.seen.length, 3);
  // DAPI was handed the transaction's bytes, and the id is that of a real
  // transaction.
  assert.equal(node.seen[0].toString("hex"), RAWTX);
  assert.equal(transactionId(Buffer.from(RAWTX, "hex")), TXID);
});

test("/tx/sendix is the same call", async () => {
  const node = await dapi(taken());
  const answer = await send([node.url], `rawtx=${RAWTX}`, { path: "/insight-api/tx/sendix" });
  assert.equal(answer.body, `{"txid":"${TXID}"}`);
});

test("recorded: a transaction that is already mined", async () => {
  const node = await dapi(
    grpcWeb(
      "grpc-status:6\r\ngrpc-message:Transaction%20already%20in%20chain:%20Transaction%20already%20in%20block%20chain\r\n",
    ),
  );
  const answer = await send([node.url], `rawtx=${RAWTX}`);
  assert.equal(answer.status, 400);
  assert.equal(answer.type, "text/html; charset=utf-8");
  assert.equal(answer.cors, "*");
  assert.equal(answer.body, "Transaction already in block chain. Code:-27");
});

test("recorded: a transaction whose inputs are spent", async () => {
  const node = await dapi(grpcWeb("grpc-status:3\r\ngrpc-message:invalid%20transaction:%20bad-txns-inputs-missingorspent\r\n"));
  const answer = await send([node.url], JSON.stringify({ rawtx: RAWTX }), { type: "application/json" });
  assert.equal(answer.status, 400);
  assert.equal(answer.body, "bad-txns-inputs-missingorspent. Code:-25");
});

test("recorded: bytes DAPI cannot read as a transaction", async () => {
  const node = await dapi(
    grpcWeb("grpc-status:3\r\ngrpc-message:invalid%20transaction:%20Attempt%20to%20access%20memory%20outside%20buffer%20bounds\r\n"),
  );
  const answer = await send([node.url], "rawtx=00");
  assert.equal(answer.status, 400);
  assert.equal(answer.body, "TX decode failed. Make sure the tx has at least one input.. Code:-22");
});

test("recorded: what is not hex gets the node's answer without leaving the relay", async () => {
  const node = await dapi(taken());
  for (const body of ["rawtx=zz", "rawtx=", "rawtx=abc", `rawtx=${RAWTX}&rawtx=${RAWTX}`]) {
    const answer = await send([node.url], body);
    assert.equal(answer.status, 400, body.slice(0, 20));
    assert.equal(answer.type, "text/html; charset=utf-8");
    assert.equal(answer.body, "TX decode failed. Make sure the tx has at least one input.. Code:-22");
  }
  // A JSON value that is not text is read as the text it prints as.
  for (const rawtx of [null, 1, true, ["ab", "cd"], {}]) {
    const answer = await send([node.url], JSON.stringify({ rawtx }), { type: "application/json" });
    assert.equal(answer.body, "TX decode failed. Make sure the tx has at least one input.. Code:-22");
  }
  assert.equal(node.seen.length, 0);
});

test("recorded: a body without rawtx", async () => {
  const node = await dapi(taken());
  for (const [body, type] of [
    ["x=1", "application/x-www-form-urlencoded"],
    ["{}", "application/json"],
    ["not json", "application/json"],
    [`rawtx=${RAWTX}`, "text/plain"],
  ]) {
    const answer = await send([node.url], body, { type });
    assert.equal(answer.status, 400);
    assert.equal(answer.type, "text/html; charset=utf-8");
    assert.equal(answer.body, "Missing parameter (expected 'rawtx' a string). Code:1");
  }
  assert.equal(node.seen.length, 0);
});

// The newer DAPI server sorts the node's codes differently: both -25 and
// -26 arrive as "rejected". These follow from its source, not a recording.
test("the newer DAPI's wording gives the same answers", async () => {
  const spent = await dapi(grpcWeb("grpc-status:9\r\ngrpc-message:Transaction%20is%20rejected:%20bad-txns-inputs-missingorspent\r\n"));
  assert.equal((await send([spent.url], `rawtx=${RAWTX}`)).body, "bad-txns-inputs-missingorspent. Code:-25");

  const rejected = await dapi(grpcWeb("grpc-status:9\r\ngrpc-message:Transaction%20is%20rejected:%20dust\r\n"));
  assert.equal((await send([rejected.url], `rawtx=${RAWTX}`)).body, "dust. Code:-26");

  // Without a message frame the status can come as headers of the response.
  const headers = await dapi((res) => {
    res.writeHead(200, {
      "Content-Type": "application/grpc-web+proto",
      "grpc-status": "6",
      "grpc-message": "Transaction%20already%20in%20chain:%20Transaction%20already%20in%20block%20chain",
    });
    res.end();
  });
  assert.equal((await send([headers.url], `rawtx=${RAWTX}`)).body, "Transaction already in block chain. Code:-27");
});

test("DAPI's verdicts map back to the node's codes", () => {
  assert.deepEqual(insightError("Transaction is rejected: Fee exceeds maximum configured by user (e.g. -maxtxfee, maxfeerate)"), {
    code: -25,
    message: "Fee exceeds maximum configured by user (e.g. -maxtxfee, maxfeerate)",
  });
  assert.deepEqual(insightError("invalid transaction: TX decode failed. Make sure the tx has at least one input."), {
    code: -22,
    message: "TX decode failed. Make sure the tx has at least one input.",
  });
  assert.deepEqual(insightError("transaction weight 400004 exceeds maximum 400000"), { code: -26, message: "tx-size" });
  assert.deepEqual(insightError("transaction is 400001 bytes; maximum is 400000 bytes"), { code: -26, message: "tx-size" });
  assert.deepEqual(insightError("Core RPC error -9: P2P is disabled"), { code: -9, message: "P2P is disabled" });
  // Not about the transaction: the address failed.
  assert.equal(insightError("upstream connect error or disconnect/reset before headers"), null);
  assert.equal(insightError("Internal error"), null);
  assert.equal(insightError(""), null);
});

test("an address that fails is passed over for the next", async () => {
  const down = await dapi((res) => {
    res.writeHead(503);
    res.end("no healthy upstream");
  });
  const unavailable = await dapi(grpcWeb("grpc-status:14\r\ngrpc-message:upstream%20connect%20error\r\n"));
  const up = await dapi(taken());
  // Wherever the relay starts in the list, it ends at the one that works.
  for (let round = 0; round < 6; round += 1) {
    const answer = await send([down.url, unavailable.url, up.url], `rawtx=${RAWTX}`);
    assert.equal(answer.status, 200);
    assert.equal(answer.body, `{"txid":"${TXID}"}`);
  }
  assert.equal(up.seen.length, 6);
});

test("a verdict on the transaction is final: no second address is asked", async () => {
  const first = await dapi(grpcWeb("grpc-status:9\r\ngrpc-message:Transaction%20is%20rejected:%20dust\r\n"));
  for (let round = 0; round < 4; round += 1) {
    assert.equal((await send([first.url, first.url, first.url], `rawtx=${RAWTX}`)).body, "dust. Code:-26");
  }
  assert.equal(first.seen.length, 4);
});

test("when no address takes it the answer is Insight's uncoded error", async () => {
  const down = await dapi((res) => {
    res.writeHead(502);
    res.end();
  });
  const answer = await send([down.url, "http://127.0.0.1:9"], `rawtx=${RAWTX}`);
  assert.equal(answer.status, 503);
  assert.equal(answer.type, "text/html; charset=utf-8");
  assert.equal(answer.body, "No DAPI address took the transaction, try again");
});

test("an answer naming another transaction is not believed", async () => {
  const liar = await dapi(taken("00".repeat(32)));
  const answer = await send([liar.url], `rawtx=${RAWTX}`);
  assert.equal(answer.status, 503);
});

test("a node error DAPI has no category for keeps its code", async () => {
  const starting = await dapi(grpcWeb("grpc-status:14\r\ngrpc-message:Core%20RPC%20error%20-9:%20P2P%20is%20disabled\r\n"));
  const answer = await send([starting.url], `rawtx=${RAWTX}`);
  assert.equal(answer.status, 400);
  assert.equal(answer.body, "P2P is disabled. Code:-9");
  // With a second address that works, the first one's trouble is not the
  // caller's.
  const up = await dapi(taken());
  for (let round = 0; round < 4; round += 1) {
    assert.equal((await send([starting.url, up.url], `rawtx=${RAWTX}`)).status, 200);
  }
});

test("markup in a message from a node is escaped", async () => {
  const node = await dapi(grpcWeb("grpc-status:9\r\ngrpc-message:Transaction%20is%20rejected:%20%3Cscript%3Ea%26b%3C/script%3E\r\n"));
  const answer = await send([node.url], `rawtx=${RAWTX}`);
  assert.equal(answer.body, "&lt;script&gt;a&amp;b&lt;/script&gt;. Code:-26");
});

test("other paths and methods get Insight's body for an unknown path", async () => {
  const node = await dapi(taken());
  const other = await send([node.url], `rawtx=${RAWTX}`, { path: "/insight-api/tx/sendmany?x=1" });
  assert.equal(other.status, 404);
  assert.equal(other.type, "application/json; charset=utf-8");
  assert.equal(other.body, '{"status":404,"url":"/insight-api/tx/sendmany?x=1","error":"Not found"}');
  const get = await send([node.url], "", { method: "GET" });
  assert.equal(get.status, 404);
  const options = await send([node.url], "", { method: "OPTIONS" });
  assert.equal(options.status, 204);
  assert.equal(options.cors, "*");
  assert.equal(node.seen.length, 0);
});

test("a body above Insight's limit is refused", async () => {
  const node = await dapi(taken());
  const answer = await send([node.url], `rawtx=${"ab".repeat(52000)}`);
  assert.equal(answer.status, 413);
  assert.equal(node.seen.length, 0);
});

test("the addresses come from the network unless they are given", () => {
  assert.equal(dapiAddresses({})[0], "https://seed-1.mainnet.networks.dash.org");
  assert.equal(dapiAddresses({ HYPHEN_NETWORK: "testnet" })[0], "https://seed-1.testnet.networks.dash.org:1443");
  assert.deepEqual(dapiAddresses({ HYPHEN_NETWORK: "regtest" }), []);
  assert.deepEqual(dapiAddresses({ HYPHEN_NETWORK: "testnet", DAPI_ADDRESSES: " https://a:1443/ ,https://b ,, " }), [
    "https://a:1443",
    "https://b",
  ]);
});
