/*!
 * Copyright (c) 2026-present, The Dash Core developers
 * SPDX-License-Identifier: MIT
 * See the accompanying file LICENSE or https://opensource.org/license/MIT
 */

// Transaction relay for the Insight-compatible API.
//
// Insight's `POST /tx/send` and `POST /tx/sendix` hand a signed transaction
// to the node. hyphend answers from its index and never writes to the node,
// so the reverse proxy sends those two requests here instead, and this file
// hands the transaction to the network through DAPI, the API that evonodes
// serve to the public (`broadcastTransaction` of its Core service).
//
// The answer is Insight's: `{"txid":"..."}` when the transaction was taken,
// and otherwise the node's own message and code as `400 <message>. Code:<n>`.
// DAPI passes the node's message on behind a prefix and drops the code, so
// both are restored here; `insightError` is that table.
//
// It needs nothing but Node.

"use strict";

const crypto = require("node:crypto");
const http = require("node:http");

const PORT = Number(process.env.BROADCAST_PORT || 3091);

// Evonodes that DAPI clients start from, by network. Any DAPI address with a
// certificate Node accepts will do; `DAPI_ADDRESSES` replaces the list.
const SEEDS = {
  mainnet: [
    "https://seed-1.mainnet.networks.dash.org",
    "https://seed-2.mainnet.networks.dash.org",
    "https://seed-3.mainnet.networks.dash.org",
    "https://seed-4.mainnet.networks.dash.org",
  ],
  testnet: [
    "https://seed-1.testnet.networks.dash.org:1443",
    "https://seed-2.testnet.networks.dash.org:1443",
    "https://seed-3.testnet.networks.dash.org:1443",
    "https://seed-4.testnet.networks.dash.org:1443",
    "https://seed-5.testnet.networks.dash.org:1443",
  ],
};

/**
 * The DAPI addresses to use: the configured list, or the seeds of the
 * network. Without either there is nowhere to send a transaction.
 *
 * @param {NodeJS.ProcessEnv} env
 * @returns {string[]}
 */
function dapiAddresses(env) {
  const configured = (env.DAPI_ADDRESSES || "")
    .split(",")
    .map((address) => address.trim().replace(/\/+$/, ""))
    .filter((address) => address.length !== 0);
  if (configured.length !== 0) {
    return configured;
  }
  return SEEDS[env.HYPHEN_NETWORK || "mainnet"] || [];
}

// How many addresses one request tries, and how long each may take. The
// proxy waits a little longer than all of them together.
const ATTEMPTS = 3;
const ATTEMPT_TIMEOUT_MS = 15000;

// Insight reads a form or JSON body of up to 100 kB.
const MAX_BODY_BYTES = 100 * 1024;

// The paths this relay stands in for, as the client asked for them.
const ROUTES = new Set(["/insight-api/tx/send", "/insight-api/tx/sendix"]);

const DAPI_METHOD = "/org.dash.platform.dapi.v0.Core/broadcastTransaction";

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, HEAD, PUT, POST, OPTIONS",
  "Access-Control-Allow-Headers":
    "Origin, X-Requested-With, Content-Type, Accept, Content-Length, Cache-Control, cf-connecting-ip",
};

// The node's answer to hex that is not a transaction.
const DECODE_FAILED = {
  code: -22,
  message: "TX decode failed. Make sure the tx has at least one input.",
};

// The node gives its general transaction error, -25, to these and its
// "rejected", -26, to every other reason a transaction is not taken.
const GENERAL_ERRORS = ["bad-txns-inputs-missingorspent", "Fee exceeds maximum configured by user"];

// What DAPI puts in front of the node's message.
const ALREADY_IN_CHAIN = "Transaction already in chain: ";
const REJECTED = "Transaction is rejected: ";
const INVALID = "invalid transaction: ";

/**
 * Turn DAPI's verdict on a transaction back into the node's error, which is
 * what Insight shows. `null` when the message is not a verdict on the
 * transaction: then the address failed, not the transaction.
 *
 * Two generations of DAPI are in use and they sort the node's codes
 * differently, so the message decides and the gRPC status does not.
 *
 * @param {string} message DAPI's `grpc-message`
 * @returns {{code: number, message: string} | null}
 */
function insightError(message) {
  if (message.startsWith(ALREADY_IN_CHAIN)) {
    return { code: -27, message: message.slice(ALREADY_IN_CHAIN.length) };
  }
  if (message.startsWith(REJECTED)) {
    const reason = message.slice(REJECTED.length);
    return { code: isGeneralError(reason) ? -25 : -26, message: reason };
  }
  if (message.startsWith(INVALID)) {
    const reason = message.slice(INVALID.length);
    if (isGeneralError(reason)) {
      return { code: -25, message: reason };
    }
    if (reason.startsWith("TX decode failed")) {
      return { code: -22, message: reason };
    }
    // DAPI reads the transaction before the node does and says in its own
    // words that it could not. The node would have said this.
    return DECODE_FAILED;
  }
  // DAPI's own size limits. The node's word for a transaction too large to
  // relay is "tx-size".
  if (/^transaction (is \d+ bytes; maximum|weight \d+ exceeds)/.test(message)) {
    return { code: -26, message: "tx-size" };
  }
  // A node error DAPI has no category for arrives with its code.
  const other = /^Core RPC error (-?\d+): (.*)$/s.exec(message);
  if (other !== null) {
    return { code: Number(other[1]), message: other[2] };
  }
  return null;
}

/**
 * @param {string} reason
 * @returns {boolean}
 */
function isGeneralError(reason) {
  return GENERAL_ERRORS.some((known) => reason.startsWith(known));
}

/**
 * The id of a serialized transaction: its double SHA-256, shown reversed.
 *
 * @param {Buffer} raw
 * @returns {string}
 */
function transactionId(raw) {
  const once = crypto.createHash("sha256").update(raw).digest();
  return crypto.createHash("sha256").update(once).digest().reverse().toString("hex");
}

/**
 * A length as a protobuf varint.
 *
 * @param {number} value
 * @returns {Buffer}
 */
function varint(value) {
  const bytes = [];
  let rest = value;
  while (rest > 0x7f) {
    bytes.push((rest & 0x7f) | 0x80);
    rest = Math.floor(rest / 128);
  }
  bytes.push(rest);
  return Buffer.from(bytes);
}

/**
 * One gRPC-Web frame: a flag byte, the length, the payload.
 *
 * @param {number} flag
 * @param {Buffer} payload
 * @returns {Buffer}
 */
function frame(flag, payload) {
  const head = Buffer.alloc(5);
  head.writeUInt8(flag, 0);
  head.writeUInt32BE(payload.length, 1);
  return Buffer.concat([head, payload]);
}

/**
 * The first string field of a protobuf message whose field 1 is a string:
 * `BroadcastTransactionResponse.transaction_id`.
 *
 * @param {Buffer} message
 * @returns {string | null}
 */
function firstString(message) {
  if (message.length < 2 || message[0] !== 0x0a) {
    return null;
  }
  let length = 0;
  let shift = 0;
  let at = 1;
  for (;;) {
    if (at >= message.length || shift > 21) {
      return null;
    }
    const byte = message[at];
    at += 1;
    length += (byte & 0x7f) * 2 ** shift;
    shift += 7;
    if ((byte & 0x80) === 0) {
      break;
    }
  }
  if (at + length > message.length) {
    return null;
  }
  return message.subarray(at, at + length).toString("utf8");
}

/**
 * Read a gRPC-Web answer: the message, and the status and text of the call.
 * Trailers come as a last frame in the body, or, when there is no message,
 * as headers of the response.
 *
 * @param {Headers} headers
 * @param {Buffer} body
 * @returns {{status: string | null, message: string, payload: Buffer | null}}
 */
function readGrpcWeb(headers, body) {
  /** @type {Map<string, string>} */
  const trailers = new Map();
  for (const name of ["grpc-status", "grpc-message"]) {
    const value = headers.get(name);
    if (value !== null) {
      trailers.set(name, value);
    }
  }
  let payload = null;
  let at = 0;
  while (at + 5 <= body.length) {
    const flag = body.readUInt8(at);
    const length = body.readUInt32BE(at + 1);
    const data = body.subarray(at + 5, at + 5 + length);
    at += 5 + length;
    if ((flag & 0x80) === 0) {
      payload = data;
      continue;
    }
    for (const line of data.toString("utf8").split("\n")) {
      const colon = line.indexOf(":");
      if (colon > 0) {
        trailers.set(line.slice(0, colon).trim().toLowerCase(), line.slice(colon + 1).trim());
      }
    }
  }
  let message = trailers.get("grpc-message") || "";
  try {
    message = decodeURIComponent(message);
  } catch {
    // Not percent-encoded after all; keep it as it came.
  }
  return { status: trailers.get("grpc-status") ?? null, message, payload };
}

/**
 * Ask one DAPI address to broadcast a transaction.
 *
 * @param {string} address
 * @param {Buffer} raw
 * @param {string} txid the id the answer has to name
 * @returns {Promise<{txid: string} | {error: {code: number, message: string}} | {failure: string}>}
 */
async function broadcastThrough(address, raw, txid) {
  // BroadcastTransactionRequest { bytes transaction = 1; }
  const request = Buffer.concat([Buffer.from([0x0a]), varint(raw.length), raw]);
  let response;
  let body;
  try {
    response = await fetch(address + DAPI_METHOD, {
      method: "POST",
      headers: {
        "Content-Type": "application/grpc-web+proto",
        Accept: "application/grpc-web+proto",
        "X-Grpc-Web": "1",
        "User-Agent": "hyphen-broadcast-relay",
      },
      body: frame(0, request),
      signal: AbortSignal.timeout(ATTEMPT_TIMEOUT_MS),
    });
    body = Buffer.from(await response.arrayBuffer());
  } catch (error) {
    return { failure: `could not be reached: ${error}` };
  }
  if (response.status !== 200) {
    return { failure: `answered HTTP ${response.status}` };
  }
  const answer = readGrpcWeb(response.headers, body);
  if (answer.status === "0") {
    const named = answer.payload === null ? null : firstString(answer.payload);
    if (named !== txid) {
      return { failure: "answered with another transaction id" };
    }
    return { txid };
  }
  const error = insightError(answer.message);
  if (error === null) {
    return { failure: `answered gRPC status ${answer.status}: ${answer.message}` };
  }
  return { error };
}

/**
 * Hand a transaction to the network: try addresses, starting anywhere in
 * the list, until one gives a verdict.
 *
 * Trying a second address after the first failed is safe. If the first did
 * take the transaction before it failed, the second finds it in its mempool
 * and answers with its id.
 *
 * @param {string[]} addresses
 * @param {Buffer} raw
 * @returns {Promise<{txid: string} | {error: {code: number, message: string}} | {failure: string}>}
 */
async function broadcast(addresses, raw) {
  const txid = transactionId(raw);
  const start = crypto.randomInt(addresses.length);
  const attempts = Math.min(ATTEMPTS, addresses.length);
  /** @type {{error: {code: number, message: string}} | null} */
  let nodeError = null;
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    const address = addresses[(start + attempt) % addresses.length];
    const outcome = await broadcastThrough(address, raw, txid);
    if ("txid" in outcome) {
      console.log(`sent ${txid} through ${address}`);
      return outcome;
    }
    if ("error" in outcome) {
      // A node error outside DAPI's categories may be that node's own
      // trouble (it is starting, it has no peers), so another is asked.
      if ([-22, -25, -26, -27].includes(outcome.error.code)) {
        console.log(`refused ${txid} at ${address}: ${outcome.error.message} (${outcome.error.code})`);
        return outcome;
      }
      nodeError = outcome;
      console.error(`${address} answered node error ${outcome.error.code}: ${outcome.error.message}`);
      continue;
    }
    console.error(`${address} ${outcome.failure}`);
  }
  return nodeError ?? { failure: "No DAPI address took the transaction, try again" };
}

/**
 * Escape a message for an answer of type `text/html`. Insight sends its
 * errors as that type; a message that came from somewhere else must not be
 * able to put markup on this origin.
 *
 * @param {string} text
 * @returns {string}
 */
function htmlText(text) {
  return text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

/**
 * @param {http.ServerResponse} res
 * @param {number} status
 * @param {string} text
 */
function sendText(res, status, text) {
  const body = htmlText(text);
  res.writeHead(status, {
    ...CORS_HEADERS,
    "Content-Type": "text/html; charset=utf-8",
    "Content-Length": Buffer.byteLength(body),
  });
  res.end(body);
}

/**
 * @param {http.ServerResponse} res
 * @param {number} status
 * @param {unknown} value
 */
function sendJson(res, status, value) {
  const body = JSON.stringify(value);
  res.writeHead(status, {
    ...CORS_HEADERS,
    "Content-Type": "application/json; charset=utf-8",
    "Content-Length": Buffer.byteLength(body),
  });
  res.end(body);
}

/**
 * Read a request body, up to the limit. `null` when it is larger.
 *
 * @param {http.IncomingMessage} req
 * @returns {Promise<Buffer | null>}
 */
async function readBody(req) {
  const chunks = [];
  let size = 0;
  for await (const chunk of req) {
    size += chunk.length;
    if (size > MAX_BODY_BYTES) {
      return null;
    }
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

/**
 * The `rawtx` member of a form or JSON body, as Insight's body parsers find
 * it. `undefined` when the body has none or is of another type.
 *
 * @param {string} contentType
 * @param {Buffer} body
 * @returns {unknown}
 */
function rawtxOf(contentType, body) {
  const type = contentType.split(";")[0].trim().toLowerCase();
  if (type === "application/json") {
    try {
      const parsed = JSON.parse(body.toString("utf8"));
      return parsed !== null && typeof parsed === "object" ? parsed.rawtx : undefined;
    } catch {
      return undefined;
    }
  }
  if (type === "application/x-www-form-urlencoded") {
    const values = new URLSearchParams(body.toString("utf8")).getAll("rawtx");
    if (values.length === 0) {
      return undefined;
    }
    // A repeated member is a list, which reads as text with commas.
    return values.length === 1 ? values[0] : values;
  }
  return undefined;
}

/**
 * @param {string[]} addresses
 * @param {http.IncomingMessage} req
 * @param {http.ServerResponse} res
 */
async function handle(addresses, req, res) {
  const url = new URL(req.url || "/", "http://relay");
  if (req.method === "OPTIONS") {
    res.writeHead(204, CORS_HEADERS);
    res.end();
    return;
  }
  // The proxy sends only POST on the two paths here. Anything else is
  // answered with Insight's body for an unknown path.
  if (!ROUTES.has(url.pathname) || req.method !== "POST") {
    sendJson(res, 404, { status: 404, url: req.url, error: "Not found" });
    return;
  }
  const body = await readBody(req);
  if (body === null) {
    sendText(res, 413, "request entity too large");
    return;
  }
  const rawtx = rawtxOf(req.headers["content-type"] || "", body);
  if (rawtx === undefined) {
    sendText(res, 400, "Missing parameter (expected 'rawtx' a string). Code:1");
    return;
  }
  // The node takes hex and nothing else; what is not hex never leaves here.
  const text = String(rawtx);
  if (!/^([0-9a-fA-F]{2})+$/.test(text)) {
    sendText(res, 400, `${DECODE_FAILED.message}. Code:${DECODE_FAILED.code}`);
    return;
  }
  const outcome = await broadcast(addresses, Buffer.from(text, "hex"));
  if ("txid" in outcome) {
    sendJson(res, 200, { txid: outcome.txid });
  } else if ("error" in outcome) {
    sendText(res, 400, `${outcome.error.message}. Code:${outcome.error.code}`);
  } else {
    // Insight's answer to an error without a code.
    sendText(res, 503, outcome.failure);
  }
}

/**
 * @param {string[]} addresses
 * @returns {http.Server}
 */
function createServer(addresses) {
  return http.createServer((req, res) => {
    handle(addresses, req, res).catch((error) => {
      console.error(`request failed: ${error}`);
      res.destroy();
    });
  });
}

if (require.main === module) {
  const addresses = dapiAddresses(process.env);
  if (addresses.length === 0) {
    console.error("no DAPI address: set DAPI_ADDRESSES, or HYPHEN_NETWORK to mainnet or testnet");
    process.exit(1);
  }
  createServer(addresses).listen(PORT, () => {
    console.log(`broadcast relay listening on ${PORT}, DAPI at ${addresses.join(", ")}`);
  });
}

module.exports = { createServer, dapiAddresses, frame, insightError, transactionId, varint };
