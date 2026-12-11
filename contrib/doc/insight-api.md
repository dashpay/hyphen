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
| `GET /txs?address=&pageNum=` | ported | The address's transactions, mempool first, then mined newest first, ten per page; see [Addresses](#addresses). `block` wins when both are given. Insight does not check the address on this route, so every address the node would not take is `Invalid address. Code:-5` |
| `POST /tx/send`, `POST /tx/sendix` | not ported | Needs a way to hand a transaction to the node; see [Remaining Work](#remaining-work) |

Fields of a transaction and where they come from:

- `vin[].scriptSig.asm` and `vout[].scriptPubKey.asm` are printed by `insight/asm.rs` in the node's notation, including the hash-type name on signatures in input scripts
- `vout[].scriptPubKey.addresses` and `.type` appear for pay-to-pubkey-hash and pay-to-script-hash only. The index files a pay-to-pubkey output under an address; the node names none, so neither does this layer
- `vout[].spentHeight` is read from the spending transaction's own row, one lookup per spent output
- `type`, `extraPayloadSize`, `extraPayload` and `cbTx` are decoded from the stored raw block
- `txlock` is true when the block is at or below the best ChainLock the daemon knows, or the daemon has seen an InstantSend lock for the transaction

### Addresses

All of these need the address index (`[indices] address`); without it they answer `503 Address index is not enabled`. The code is in `insight/addr.rs`.

| Route | Status | Source in Hyphen |
| --- | --- | --- |
| `GET /addr/:addr`, `GET /addrs/:addrs` | ported | `address_stats` for the totals, `address_txs` for `transactions`, the live mempool view for the unconfirmed fields. `noTxList=1` drops the list; `from` and `to` cut it when both are given. For `/addrs` the totals are added up and `addrStr` is an array |
| `GET /addr/:addr/balance`, `/totalReceived`, `/totalSent`, `/unconfirmedBalance`, and the same four under `/addrs/:addrs` | ported | One amount in base units as a bare JSON number |
| `GET /addr/:addr/utxo`, `GET /addrs/:addrs/utxo`, `POST /addrs/utxo` | ported | `utxo_set`, with the mempool's outputs ahead of the mined ones and the outputs a mempool transaction spends left out |
| `GET /addrs/:addrs/utxopage`, `POST /addrs/utxopage` | ported | The same list in the node service's own field names, cut by `from` and `to` and filtered by `fromHeight` and `toHeight` |
| `GET /addrs/:addrs/txs`, `POST /addrs/txs` | ported | Full transactions as on `/tx`, with `from`, `to`, `noAsm`, `noScriptSig`, `noSpent`. A transaction still in the mempool has `blockheight: -1`, no `blockhash`, and the time of the request as `time` |

Insight builds these answers from four lists the node's address index gives it, and adds offset paging. Hyphen's index reads one address at a time and pages by cursor, so the lists are rebuilt in the node's order first. What that order is was read from the sources and then checked against the live service:

- **`transactions` of one address** are in index order: by height, then by position in the block. **Of several addresses** they are ordered by height and then by the transaction id's hex text. Insight reverses either list. Two transactions of one block can therefore swap places when a second address joins the request
- **Totals are added per address named.** An address named twice counts twice; its transactions are still listed once
- **`txApperances` counts distinct mined transactions**, which for several addresses means reading every history row of each
- **Unspent outputs** are read address by address in the order of the node's index (transaction id bytes, then the output index as stored) and sorted by height after each address with a sort that is not stable. The order of outputs that share a height is whatever that sort leaves; `insight/nodesort.rs` repeats it step for step
- **`scriptPubKey` of a mined output** is the output's own script, so a pay-to-pubkey output filed under its key's address shows the pay-to-pubkey script. Of a mempool output it is the script that pays to the address, which is what Insight builds for those
- **`/utxopage` prints the node service's items as they are**: `outputIndex` and `script` where `/utxo` has `vout` and `scriptPubKey`, no `amount`, no `confirmations`, and `timestamp` on a mempool output. `totalItems` counts mined outputs only, and outputs a mempool transaction spends are dropped after the page is cut, so a page can come out short
- **`fromHeight` or `toHeight` on `/addrs/.../txs` empties `items`.** The node service filters a list of transaction ids on a `height` they do not carry. `totalItems` and the echoed heights are still there

Limits and refusals, with Insight's texts:

| Case | Answer |
| --- | --- |
| Summary: `to - from` above 1000 | `503 "from" (0) and "to" (1001) range should be less than or equal to 1000` |
| History: `to - from` above 50. Ten per request when `to` is not given | `503 "from" (0) and "to" (51) range should be less than or equal to 50` |
| Any list: `from` not below `to` | `503 Invalid state: "from" (5) is expected to be less than "to" (2)` |
| History and `/utxopage`: `fromHeight` not below `toHeight` | `503 Invalid state: "fromHeight" (5) is expected to be less than "toHeight" (1)` |
| `/utxopage`: `from` above `to`; `to - from` above 1000 | `400 fromArg higher than toArg. Code:2`; `400 range exceeds max of 1000. Code:3` |
| A negative `from` or `to` | Counts from the end of the list, as JavaScript's `slice` does |

An address is checked twice, as in Insight. First by Insight's address library, which knows mainnet and testnet at once: `400 Invalid address: <reason>. Code:1`, the reason being `Non-base58 character`, `Input string too short`, `Checksum mismatch`, `Address buffers must be exactly 21 bytes.` or `Address has mismatched network type.` (the last two end in a full stop of their own). Then by the node, which takes only its own network: `400 Invalid address. Code:-5`, except on `/addrs/.../utxo`, where Insight turns that into an empty list. An empty first address is `400 Must include address. Code:1`. White space around an address is accepted by both.

The POST routes read `addrs`, `from`, `to`, `fromHeight` and `toHeight` from a form or a JSON object of at most 100 kB; the query string wins over the body.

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
- **A negative `pageNum`** is read as page zero on `/txs?block=`. On `/txs?address=` it does what it does in Insight
- **The unconfirmed fields come from the daemon's mempool view**, which holds the most recent transactions (`[live] recent_mempool_txs`, 250 by default), not the whole mempool, and is empty with `[live] enable_mempool` off. `ts` and the order of mempool entries follow the time the daemon first saw a transaction. A transaction that is in the view and already indexed counts as mined
- **A spend by a mempool transaction is not shown on the output it spends.** Insight prints the spender in `spentTxId` with `spentHeight: -1`; here the three fields stay `null` until the spender is mined. The address routes do leave such an output out of the unspent lists
- **Long histories are refused.** The index pages by cursor, so an offset deep into one address, or a request for several addresses, reads every row before it. A request that would read more than 50,000 history rows answers `503 Address has more history than one request reads here`; one that would read more than 100,000 unspent outputs answers `503 Address has more unspent outputs than one request reads here`. Insight has neither limit
- **`/utxopage` with a window the node service refuses answers `503`** with the assertion's text (`from` equal to `to`, or `fromHeight` not below `toHeight`). No answer of Insight's is recorded for these windows
- **A POST without a usable `addrs` answers `500` with one line**, such as `TypeError: Cannot read properties of undefined (reading 'split')`. Insight's handler throws there and Express prints a page with the stack trace. A body that is not JSON answers `400`, one above 100 kB `413`, likewise with one line
- **An address with a character outside Latin-1** is always `Checksum mismatch`. Insight's decoder does not refuse such a character; it decodes garbage, which for a string of a few characters can fail the length test first
- **The body of a GET request is ignored**, and a compressed request body is not unpacked. Insight reads `addrs` and the paging options from either

Not yet compared with the node, because no recorded answer covers them: the names of uncommon script opcodes; `vin[].addr` for an input that spends a pay-to-pubkey output; a trigger on the governance routes (none existed when the answers were recorded; what is served follows from Insight's code); every answer with a mempool transaction in it (built from the Insight sources); two unspent outputs of one address at the same height; and the heap sort the node's sort falls back to on input built to defeat it.

## How It Is Checked

The tests in `pkgs/daemon/src/insight` hold answers recorded from the live service and expect the same bytes back:

- Mainnet block 2585009 as Insight served it (the raw block, the block summary and both pages of `/txs?block=`) is stored under `insight/fixtures`. The tests rebuild the index rows from those answers, serve the pages, and compare them byte for byte. This covers the coinbase with its `cbTx`, thirteen transactions with 67 inputs and 61 outputs, script notation, amounts, spent outputs and ChainLock state
- Block 100 covers the early chain: a pay-to-pubkey coinbase, the first reward era, and a block without a pool
- The status routes, the error bodies, the JSONP wrapper, the `404` body and the CORS headers are each compared with the recorded answer for the same request
- Governance starts from the node's side: what the mainnet node answered to `gobject list all proposals` and `gobject get`, the calls the refresh makes, was recorded in the same moment as Insight's answers (block 2585088, 28 proposals). The tests put the node's answers through the refresh's own row builder and expect Insight's `/gobject/list` and `/gobject/get` byte for byte, and `/gobject/votes/current`, `/gobject/info` and `/gobject/count` byte for byte up to the `id`
- The superblock budget is compared with Insight's answer at thirty heights: before the first superblock, on both sides of each yearly decline and of the height from which the share doubled, and far beyond the tip. The ways a height can be written or be refused are each compared with the recorded answer
- The address routes are checked against four sets of mainnet addresses, chosen old and quiet so the recordings stay true:
  - one address with 23 transactions and 21 unspent outputs: its summary with every paging variant, the four figures, `/utxo`, `/utxopage`, two windows of `/addrs/.../txs` and two pages of `/txs?address=`
  - two addresses that were paid and spent by the same two transactions in one block, which shows the two orders of `transactions`, the doubled totals of an address named twice, and the three `no…` switches on a spending transaction
  - two addresses with 360 unspent outputs at heights they mostly share, recorded in both orders of the two, which pins the node's unstable sort
  - the address of the key that the coinbase of block 1000 pays to, whose unspent output shows the pay-to-pubkey script it has and not the address's
- `fixtures/mainnet-addr-answers.json` holds 73 recorded requests whose answers do not depend on the tip, among them every address refusal; one test replays them all and compares status, content type and body

What the tests cannot show is that the index rows Hyphen builds from a real chain are the rows the tests assume. That needs a synced instance next to an Insight host and a comparison of the two over a list of paths.

## Remaining Work

In the order a drop-in replacement needs it:

1. **Compare against a synced instance**, and keep the comparison as a script that can be rerun before a release
2. **Address reads by offset.** The address routes walk the index's cursors to reach an offset and read every history row to merge several addresses. A read of `address_txs` by offset, a count of distinct transactions over several addresses, and a merged read would remove the row limits under [Known Differences](#known-differences) and most of the cost
3. **Mempool transactions** on `/tx` and `/rawtx`, from the live mempool view. The JSON of one is already built for the address routes
4. **Sending transactions.** `POST /tx/send` and `/tx/sendix` need `sendrawtransaction` on the node, with the node's error codes passed back. REST handlers have no route to the node today, by design, so this needs a decision on where a write path lives
5. **`/blocks`**, once `hyphen-db` can list blocks by time range
6. **The remaining special-transaction objects**, each checked against a recorded answer of its type
7. **Sporks and `/messages/verify`**, and of governance `/gobject/check`, `/gobject/deserialize` and, with the write path of point 4, `/gobject/submit`
8. **The socket.io events**, if any client still depends on them
9. **`spentHeight` in one read.** `hyphen-db` knows the spend height of an output; carrying it on the output row would save a lookup per spent output
