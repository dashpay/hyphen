/*!
 * Copyright (c) 2026-present, The Dash Core developers
 * SPDX-License-Identifier: MIT
 * See the accompanying file LICENSE or https://opensource.org/license/MIT
 */

// Exchange-rate relay for the Insight-compatible API.
//
// Insight's `/currency` route does not read the chain: it fetches exchange
// rates from a third party and passes them on. hyphend answers from its index
// and has no route to the internet, so the reverse proxy sends that one path
// here instead. This file follows Insight's own controller (`lib/currency.js`
// in insight-api) so that the answer is the same: the rates are fetched when a
// request finds them older than the refresh interval, the request waits for
// that fetch, and when the fetch fails the last known rates are served.
//
// It needs nothing but Node.

"use strict";

const http = require("node:http");

const PORT = Number(process.env.CURRENCY_PORT || 3090);
const SOURCE_URL = process.env.CURRENCY_SOURCE_URL || "https://www.dashcentral.org/api/v1/public";
// Insight's `currencyRefresh` option, in minutes.
const REFRESH_MS = Number(process.env.CURRENCY_REFRESH_MINUTES || 10) * 60000;
// Insight sets no limit on the fetch; a source that hangs must not hang every
// caller here.
const FETCH_TIMEOUT_MS = 10000;

// The path this relay stands in for. The proxy passes the public URL through,
// so the answers that quote a URL quote the one the client asked for.
const ROUTE = "/insight-api/currency";

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, HEAD, PUT, POST, OPTIONS",
  "Access-Control-Allow-Headers":
    "Origin, X-Requested-With, Content-Type, Accept, Content-Length, Cache-Control, cf-connecting-ip",
};

// The two characters that are legal inside JSON text but end a line in
// JavaScript, so a JSONP answer has to escape them. Built from their numbers
// so that this file never holds the characters themselves.
const LINE_SEPARATORS = new RegExp(`[${String.fromCharCode(0x2028, 0x2029)}]`, "g");
const BACKSLASH = String.fromCharCode(92);

// What Insight serves before its first successful fetch.
let exchangeRates = { dash_usd: 0, btc_usd: 0, btc_dash: 0 };
let fetchedAt = Date.now();
/** @type {Promise<void> | null} */
let refreshing = null;

/**
 * Fetch the rates once. A failure of any kind leaves the last rates in place.
 */
async function refresh() {
  try {
    const response = await fetch(SOURCE_URL, {
      headers: { "User-Agent": "hyphen-currency-relay" },
      signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
    });
    if (response.status !== 200) {
      console.error(`rate source answered ${response.status}`);
      return;
    }
    const rates = (await response.json()).exchange_rates;
    if (rates === null || typeof rates !== "object" || typeof rates.dash_usd !== "number") {
      console.error("rate source answered without exchange rates");
      return;
    }
    // Insight passes the source's object on as it is and adds one member.
    rates.bitstamp = rates.dash_usd; // backwards compatibility
    exchangeRates = rates;
  } catch (error) {
    console.error(`rate source could not be read: ${error}`);
  }
}

/**
 * The rates for one request, fetched first when they are due.
 */
async function currentRates() {
  const now = Date.now();
  if (exchangeRates.dash_usd === 0 || now >= fetchedAt + REFRESH_MS) {
    // Requests that arrive during a fetch wait for it rather than start
    // their own.
    if (refreshing === null) {
      fetchedAt = now;
      refreshing = refresh().finally(() => {
        refreshing = null;
      });
    }
    await refreshing;
  }
  return exchangeRates;
}

/**
 * Write a JSON answer the way Express's `res.jsonp` does: wrapped in a
 * function call when the request names a callback.
 *
 * @param {http.IncomingMessage} req
 * @param {http.ServerResponse} res
 * @param {number} status
 * @param {URLSearchParams} query
 * @param {unknown} value
 */
function sendJsonp(req, res, status, query, value) {
  let body = JSON.stringify(value);
  let contentType = "application/json; charset=utf-8";
  const callback = query.getAll("callback")[0];
  if (typeof callback === "string" && callback.length !== 0) {
    const name = callback.replace(/[^[\]\w$.]/g, "");
    // Legal in JSON, but line ends in JavaScript.
    body = body.replace(LINE_SEPARATORS, (ch) => `${BACKSLASH}u${ch.charCodeAt(0).toString(16)}`);
    body = `/**/ typeof ${name} === 'function' && ${name}(${body});`;
    contentType = "text/javascript; charset=utf-8";
  }
  res.writeHead(status, {
    ...CORS_HEADERS,
    "X-Content-Type-Options": "nosniff",
    "Content-Type": contentType,
    "Content-Length": Buffer.byteLength(body),
  });
  res.end(req.method === "HEAD" ? undefined : body);
}

/**
 * @param {http.IncomingMessage} req
 * @param {http.ServerResponse} res
 */
async function handle(req, res) {
  const url = new URL(req.url || "/", "http://relay");
  if (req.method === "OPTIONS") {
    res.writeHead(204, CORS_HEADERS);
    res.end();
    return;
  }
  // Insight has this route for GET only, and answers everything else with
  // its body for an unknown path.
  if (url.pathname !== ROUTE || (req.method !== "GET" && req.method !== "HEAD")) {
    sendJsonp(req, res, 404, url.searchParams, { status: 404, url: req.url, error: "Not found" });
    return;
  }
  sendJsonp(req, res, 200, url.searchParams, { status: 200, data: await currentRates() });
}

http
  .createServer((req, res) => {
    handle(req, res).catch((error) => {
      console.error(`request failed: ${error}`);
      res.destroy();
    });
  })
  .listen(PORT, () => {
    console.log(`currency relay listening on ${PORT}, source ${SOURCE_URL}`);
  });
