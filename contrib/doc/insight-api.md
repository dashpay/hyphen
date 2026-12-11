# Insight API Compatibility

**Table of Contents**

- [Purpose](#purpose)
- [Contract](#contract)
- [Route Map](#route-map)
  - [Status](#status)
  - [Blocks](#blocks)
  - [Transactions](#transactions)
  - [Addresses](#addresses)
  - [Governance](#governance)
  - [Other Routes](#other-routes)
  - [WebSocket Events](#websocket-events)
- [Known Differences](#known-differences)
- [How It Is Checked](#how-it-is-checked)
- [Remaining Work](#remaining-work)

## Purpose

Hyphen serves two public APIs:

- `/api/v1` is Hyphen's own API. Its rules are in the [REST guide](guide-api-rest.md)
- `/insight-api` reproduces the [Insight API](https://github.com/dashpay/insight-api), so that a client written against Insight keeps working when the host behind it becomes Hyphen

The compatibility layer is a port of Insight's behaviour, not a design. Where Insight and the REST guide disagree, `/insight-api` follows Insight: coin amounts are doubles, times are Unix seconds, pages are offsets, and errors are plain text. None of that may leak into `/api/v1`.

The reference is Insight API 4.0.8 on Dash Core 22, as `insight.dash.org` served it in December 2026. Insight forwards much of what the node says, so parts of the contract are really the node's: its error messages and codes, its script notation, and the precision it prints numbers with.

The code is in `pkgs/daemon/src/insight`. It reads the same index and live state as `/api/v1` and never asks the node at request time.

## Contract

These hold for every route and are implemented once, in `insight/mod.rs`.

| Insight behaviour | Here |
| --- | --- |
| JSON answers go through Express's `res.jsonp`: `application/json; charset=utf-8` with `X-Content-Type-Options: nosniff` | Same |
| A `callback` query parameter turns the answer into JSONP: `/**/ typeof cb === 'function' && cb(<json>);` as `text/javascript`, with the callback name reduced to `[A-Za-z0-9_$.[\]]` | Same |
| Errors are plain text as `text/html`: `404 Not found`, `400 <message>. Code:<code>` for an error the node reported with a code, `503 <message>` for one without | Same. The node's messages and codes are reproduced for the cases listed under each route. A storage failure is a `503` |
| An unknown path, or a known path with a method no route takes, answers `404` with `{"status":404,"url":"<original url>","error":"Not found"}` | Same |
| Every response carries `Access-Control-Allow-Origin: *`, `-Methods: GET, HEAD, PUT, POST, OPTIONS` and Insight's `-Headers` list. `OPTIONS` answers `204` with no body | Same. Hyphen's `[api] cors_origin` setting does not apply under `/insight-api` |
| Field order follows the order Insight builds its objects in | Same; response structs declare fields in Insight's order |
| Numbers print as JavaScript prints doubles: `500` for an integral value, `0.00000546` down to one millionth, exponent notation below that | Same (`insight/num.rs`) |
| Doubles that came from the node carry sixteen significant digits, because that is how the node prints them | Same for difficulty, the only such value so far |

## Route Map

Status of each route: **ported** means it is served and tested against answers recorded from the live service; **partial** means it is served with a stated gap; **not ported** means the path answers with Insight's `404` body.

### Status

| Route | Status | Source in Hyphen |
| --- | --- | --- |
| `GET /status`, `?q=getInfo` | ported | Index tip for `blocks` and `difficulty`; the node's `getnetworkinfo`, as the live network refresh keeps it, for `version`, `protocolversion`, `timeoffset`, `connections`, `relayfee` and `errors`. Needs `[live] enable_network`; `503` until the first refresh |
| `GET /status?q=getDifficulty` | ported | `bits` of the index tip |
| `GET /status?q=getLastBlockHash` | ported | Index tip |
| `GET /status?q=getBestBlockHash` | ported | Index tip. Insight asks the node, so the two can differ by the blocks Hyphen has not indexed yet |
| `GET /status?q=getBestChainLock` | ported | Live ChainLock snapshot. Without one, the node's `Unable to find any ChainLock. Code:-32603` |
| `GET /sync` | ported | Index tip against the node's height. Insight reports the node's own verification progress; here `syncPercentage` is how far the index is |
| `GET /peer` | ported | Fixed values, as in Insight |
| `GET /version` | ported | The Insight release this layer reproduces |

### Blocks

| Route | Status | Source in Hyphen |
| --- | --- | --- |
| `GET /block/:blockHash` | ported | `blocks`, the block's transaction ids, the previous block for `reward`, the coinbase input script for `poolInfo`. A short all-digit argument is a height. Every failure is `404 Not found` |
| `GET /rawblock/:blockHash` | ported | Stored raw block |
| `GET /block-index/:height` | ported | `blocks`. `parseInt` semantics; the node's `-1` and `-8` errors |
| `GET /block-headers/:blockIdentifier[/:nbOfBlock]` | ported | `blocks`, read height by height; `medianTime` from the eleven blocks ending at each header. 25 headers by default, 250 at most |
| `GET /blocks?blockDate=&startTimestamp=&limit=` | not ported | Needs a block query by time range in `hyphen-db` (`idx_blocks_time` exists; no query uses it for a range) |

`reward` is Insight's own formula, evaluated from the previous block's difficulty and height. It is not what the block paid out, and it is reproduced as it is.

`poolInfo` uses Insight's `pools.json`, copied unchanged, with Insight's matching: search strings in table order, read as regular expressions.

### Transactions

| Route | Status | Source in Hyphen |
| --- | --- | --- |
| `GET /tx/:txid` | partial | Transaction index, with all inputs and outputs however many there are. Gaps: transactions still in the mempool answer `404`; of the special-transaction objects only `cbTx` is built |
| `GET /rawtx/:txid` | partial | Cut from the stored raw block. Mempool transactions answer `404` |
| `GET /txs?block=&pageNum=` | ported | As `/tx`, ten per page |
| `GET /txs?address=&pageNum=` | not ported | Answers `503`. Needs the address work below |
| `POST /tx/send`, `POST /tx/sendix` | not ported | Needs a way to hand a transaction to the node; see [Remaining Work](#remaining-work) |

Fields of a transaction and where they come from:

- `vin[].scriptSig.asm` and `vout[].scriptPubKey.asm` are printed by `insight/asm.rs` in the node's notation, including the hash-type name on signatures in input scripts
- `vout[].scriptPubKey.addresses` and `.type` appear for pay-to-pubkey-hash and pay-to-script-hash only. The index files a pay-to-pubkey output under an address; the node names none, so neither does this layer
- `vout[].spentHeight` is read from the spending transaction's own row, one lookup per spent output
- `type`, `extraPayloadSize`, `extraPayload` and `cbTx` are decoded from the stored raw block
- `txlock` is true when the block is at or below the best ChainLock the daemon knows, or the daemon has seen an InstantSend lock for the transaction

### Addresses

None of these is ported. The index holds what they need (`address_stats`, `address_txs`, `utxo_set`, and the live mempool view for the unconfirmed fields), but Insight's paging is by offset and its multi-address answers merge several addresses, and `hyphen-db` has queries for neither yet.

| Route | Notes |
| --- | --- |
| `GET /addr/:addr`, `GET /addrs/:addrs` | Summary with `transactions`, newest first, cut by `from` and `to`; `noTxList=1` drops the list. For several addresses the sums are combined and `addrStr` is an array |
| `GET /addr/:addr/balance`, `/totalReceived`, `/totalSent`, `/unconfirmedBalance`, and the same four under `/addrs/:addrs` | One number from the summary |
| `GET /addr/:addr/utxo`, `GET /addrs/:addrs/utxo`, `POST /addrs/utxo` | Unspent outputs, newest first, mempool outputs ahead of mined ones |
| `GET /addrs/:addrs/utxopage`, `POST /addrs/utxopage` | The same with `from`, `to`, `fromHeight`, `toHeight` and `totalItems` |
| `GET /addrs/:addrs/txs`, `POST /addrs/txs` | Full transactions of several addresses with `from`, `to`, `noAsm`, `noScriptSig`, `noSpent` |

### Governance

Insight forwards each of these to a node RPC and reshapes some of the answers. Here the read routes are answered from what the governance refresh keeps in live state, so they need `[live] enable_governance`. They answer `503` until the first refresh has finished, because before it "unknown object" would not be true.

| Route | Status | Source in Hyphen |
| --- | --- | --- |
| `GET /gobject/list[/:filter]` | ported | The proposals in live state that the node counts as valid, in the node's order. `trigger` lists triggers; any other filter lists proposals, as in Insight |
| `GET /gobject/get/:hash` | ported | The object in live state, with the node's errors for a malformed or unknown hash. The valid, delete and endorsed tallies are always zero |
| `GET /gobject/votes/current/:hash` | ported | The object's current votes in live state, put back into the node's order |
| `GET /gobject/info` | ported | The node's `getgovernanceinfo`, read with every governance refresh |
| `GET /gobject/count` | ported | The node's `gobject count`, read with every governance refresh |
| `GET /governance/budget/:blockindex` | ported, mainnet only | Computed from the height and mainnet's subsidy schedule. On another network it answers `503`: the daemon is not told that network's parameters |
| `GET /gobject/votes/:hash` | not ported | Broken on the live service: the node no longer has `gobject getvotes`, so every call is answered `400` with the node's help text |
| `GET /gobject/check/:hexdata`, `/gobject/deserialize/:hexdata` | not ported | The node validates or re-prints the caller's data. Both could be computed without the node, but its JSON reader and every message of its proposal check would have to be reproduced |
| `POST /gobject/submit` | not ported | A write; needs the node, like `/tx/send` |

How the answers are shaped:

- `/gobject/list` and `/gobject/get` are built by Insight from the node's answer: `DataObject` holds seven members of the object's data (`end_epoch`, `name`, `payment_address`, `payment_amount`, `start_epoch`, `type`, `url`), each only when the data has it. A trigger has one of them, so it shows as `{"type":2}`
- `/gobject/votes/current`, `/gobject/info`, `/gobject/count` and `/governance/budget` are the node's JSON-RPC reply passed on whole: `{"result":...,"error":null,"id":<number>}`. The `id` is a number below 100000 that Insight's RPC client draws at random for each call. It is drawn at random here too
- Live state receives objects and votes sorted by hash. The node's order is restored: objects by their hash as stored (the displayed hex read from its end), votes by the voting masternode's collateral outpoint and then by signal

### Other Routes

| Route | Status | Notes |
| --- | --- | --- |
| `GET /masternodes/list`, `GET /masternodes/validate/:payee` | ported | Insight's fixed deprecation notice |
| `GET /utils/estimatefee` | ported | The live service answers every call with the node's `Method not found. Code:-32601`, because the node removed `estimatefee`. So does this layer |
| `GET /sporks` | not ported | `spork show` on the node |
| `GET /currency` | not ported | Insight fetches exchange rates from a third party every ten minutes |
| `GET /messages/verify`, `POST /messages/verify` | not ported | Verifies a signed message against an address; needs public-key recovery |

### WebSocket Events

Insight's host also serves socket.io. Clients join the room `inv` and receive `tx` (`{txid, valueOut, vout: [{address: satoshis}], isRBF, txlock}`), `txlock` (the same for a locked transaction) and `block` (a block hash), and can subscribe to transactions of single addresses. None of this is ported. Hyphen has the same facts on `/api/v1/stream` as server-sent events; a socket.io endpoint that speaks Insight's protocol would be a separate piece of work.

## Known Differences

These are differences in what a client can observe on the ported routes.

- **The tip is the index tip.** Everything is as of the last block Hyphen has indexed, which trails the node by the time one block takes to ingest
- **Mempool transactions are not visible** on `/tx` and `/rawtx` yet. Insight shows them with `blockheight: -1` and `confirmations: 0`
- **Blocks off the main chain answer `404`.** Insight serves an orphaned block with `confirmations: -1` and `isMainChain: false`
- **Special-transaction objects other than `cbTx` are missing**: `proRegTx`, `proUpServTx`, `proUpRegTx`, `proUpRevTx`, `qcTx` and `mnhfTx`. `type`, `extraPayloadSize` and `extraPayload` are present for all of them
- **`txlock` depends on what the daemon has seen.** A transaction mined before the daemon's ChainLock start, or with the ChainLock overlay off, reports `false` unless its InstantSend lock was seen
- **Markup in a request value is escaped in the error that quotes it.** Insight's errors are `text/html` and quote what the caller sent as it came, so a crafted link can put markup on the service's origin. Here `&`, `<` and `>` in the quoted value are escaped. No well-formed hash, height or address contains them
- **A reorganisation during a request answers `503`** with `Chain reorganised during the request, try again`. A block or transaction answer is assembled from several reads of the index; when the block at that height changed between them, the request fails instead of mixing two branches
- **`known_block` in `getBestChainLock` is about the index**: it says whether Hyphen has indexed the locked block. The node's own value can be `true` a moment earlier
- **`txlock` follows the lock's block, not only its height.** When the index holds a different block at the locked height, nothing on the indexed branch is reported as locked
- **Governance is as of the last refresh.** Insight asks the node on every request and caches `info` and `count` briefly; here objects, votes, `info` and `count` are as old as the last governance refresh (`governance_refresh_secs`, sooner when the node announces an object or vote)
- **The valid, delete and endorsed tallies in `/gobject/get` are fixed at zero.** Proposals are voted on with the funding signal; the others are unused in practice. A proposal that does carry such a vote shows it on Insight and not here. `/gobject/votes/current` still lists the vote itself
- **Only proposals have their votes kept.** Triggers exist in the days before a superblock; they are listed and shown, but `/gobject/votes/current` for a trigger answers with an empty `result`
- **An object whose data is not JSON is left out of `/gobject/list`.** Insight fails the whole request on such an object
- **Express conveniences are not reproduced**: `ETag` and `304` answers, case-insensitive paths, the optional trailing slash, and the `X-Powered-By` header
- **No rate limiter and no `Cache-Control`.** Insight's limiter (`429`) and its optional cache headers belong to the deployment; the nginx in `contrib/deploy` limits requests
- **A negative `pageNum`** is read as page zero

Not yet compared with the node, because no recorded answer covers them: the names of uncommon script opcodes, `vin[].addr` for an input that spends a pay-to-pubkey output, and a trigger on the governance routes (none existed when the answers were recorded; what is served follows from Insight's code).

## How It Is Checked

The tests in `pkgs/daemon/src/insight` hold answers recorded from the live service and expect the same bytes back:

- Mainnet block 2585009 as Insight served it (the raw block, the block summary and both pages of `/txs?block=`) is stored under `insight/fixtures`. The tests rebuild the index rows from those answers, serve the pages, and compare them byte for byte. This covers the coinbase with its `cbTx`, thirteen transactions with 67 inputs and 61 outputs, script notation, amounts, spent outputs and ChainLock state
- Block 100 covers the early chain: a pay-to-pubkey coinbase, the first reward era, and a block without a pool
- The status routes, the error bodies, the JSONP wrapper, the `404` body and the CORS headers are each compared with the recorded answer for the same request
- Governance starts from the node's side: what the mainnet node answered to `gobject list all proposals` and `gobject get`, the calls the refresh makes, was recorded in the same moment as Insight's answers (block 2585088, 28 proposals). The tests put the node's answers through the refresh's own row builder and expect Insight's `/gobject/list` and `/gobject/get` byte for byte, and `/gobject/votes/current`, `/gobject/info` and `/gobject/count` byte for byte up to the `id`
- The superblock budget is compared with Insight's answer at thirty heights: before the first superblock, on both sides of each yearly decline and of the height from which the share doubled, and far beyond the tip. The ways a height can be written or be refused are each compared with the recorded answer

What the tests cannot show is that the index rows Hyphen builds from a real chain are the rows the tests assume. That needs a synced instance next to an Insight host and a comparison of the two over a list of paths.

## Remaining Work

In the order a drop-in replacement needs it:

1. **Compare against a synced instance**, and keep the comparison as a script that can be rerun before a release
2. **Addresses.** Offset reads over `address_txs` and `utxo_set`, a merged read for several addresses, and the unconfirmed fields from the live mempool view. This also completes `/txs?address=`
3. **Mempool transactions** on `/tx` and `/rawtx`, from the live mempool view
4. **Sending transactions.** `POST /tx/send` and `/tx/sendix` need `sendrawtransaction` on the node, with the node's error codes passed back. REST handlers have no route to the node today, by design, so this needs a decision on where a write path lives
5. **`/blocks`**, once `hyphen-db` can list blocks by time range
6. **The remaining special-transaction objects**, each checked against a recorded answer of its type
7. **Sporks and `/messages/verify`**, and of governance `/gobject/check`, `/gobject/deserialize` and, with the write path of point 4, `/gobject/submit`
8. **The socket.io events**, if any client still depends on them
9. **`spentHeight` in one read.** `hyphen-db` knows the spend height of an output; carrying it on the output row would save a lookup per spent output
