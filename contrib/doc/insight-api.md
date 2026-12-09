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
  - [Signed Messages](#signed-messages)
  - [Sending a Transaction](#sending-a-transaction)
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
| One route, `/messages/verify`, answers through `res.json` instead: plain JSON whatever the request says about a callback, and without the `nosniff` header | Same |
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
| `GET /blocks?blockDate=&startTimestamp=&limit=` | ported | `blocks`, selected by block time, and for each block listed the input script of its first transaction for `poolInfo`. See [below](#blocks-of-a-day) |

`reward` is Insight's own formula, evaluated from the previous block's difficulty and height. It is not what the block paid out, and it is reproduced as it is.

`poolInfo` uses Insight's `pools.json`, copied unchanged, with Insight's matching: search strings in table order, read as regular expressions.

#### Blocks of a Day

`/blocks` lists the blocks whose time lies between the start of `blockDate` and the same time a day later, both ends included. Without `blockDate` the day is today (UTC); `startTimestamp` takes the place of the later end. Insight gets the list from the node's timestamp index and then works on it in a fixed order, which is repeated here step for step:

- The node orders the blocks by time and, for equal times, by the hash as stored (the displayed hex read from its end). Insight turns that list round, keeps the first `limit` entries (200 unless given) and sorts what is left by height. Block times do not rise with height, so the blocks kept are the newest by time, not the highest. Of mainnet's blocks up to the time of block 100, the three kept are 100, 98 and 97
- `limit` is read with `parseInt`. A value that is no number cuts nothing; zero lists nothing and still reports `more`; a negative value drops that many blocks from the old end
- `pagination.next` is the date of the window's later end, `prev` the day before `blockDate`, `currentTs` the later end less one second, and `current` the `blockDate` as it was sent. `moreTs` appears with `more` and is always the window's later end: Insight means it to be the time of the oldest block listed and never changes it
- The genesis block is never listed. The node's index leaves it out

Refusals, with Insight's and the node's texts:

| Case | Answer |
| --- | --- |
| `blockDate` has no `dddd-dd-dd` in it | `503 Please use yyyy-mm-dd format` |
| A date JavaScript cannot read, such as month 13: the node is asked with no number | `400 JSON value is not an integer as expected. Code:-1` |
| A bound that does not fit 32 bits, from a date before 1901 or after 2038 or from `startTimestamp` | `400 JSON integer out of range. Code:-1` |

A day of the month up to 31 is taken for every month and runs on into the next one (`2014-02-30` is 2 March), as it does in the JavaScript engine Insight runs on.

The index has no read by time, so the window is found on height. A block is later than the median time of the eleven blocks before it, and that median never falls; a search over heights therefore finds the highest block that can lie in the window. From there the blocks are read downwards until the median of eleven blocks is more than a day before the window's start, or until the blocks that survive `limit` are known. A window of one day costs about two days of block rows wherever the day lies in the chain, and two reads per block listed for `poolInfo`.

### Transactions

| Route | Status | Source in Hyphen |
| --- | --- | --- |
| `GET /tx/:txid` | partial | Transaction index, with all inputs and outputs however many there are. A transaction the index does not have is looked for in the live mempool view. Gap: of the special-transaction objects only `cbTx` is built |
| `GET /rawtx/:txid` | ported | Cut from the stored raw block; for a transaction in the mempool view, the bytes the node sent |
| `GET /txs?block=&pageNum=` | ported | As `/tx`, ten per page |
| `GET /txs?address=&pageNum=` | ported | The address's transactions, mempool first, then mined newest first, ten per page; see [Addresses](#addresses). `block` wins when both are given. Insight does not check the address on this route, so every address the node would not take is `Invalid address. Code:-5` |
| `POST /tx/send`, `POST /tx/sendix` | served by the deployment, not by hyphend | Insight hands the transaction to the node. hyphend never writes to the node, so `POST` on these paths answers Insight's `404` body here. The reverse proxy in `contrib/deploy` sends the two requests to a small container that hands the transaction to the network through DAPI (`broadcastTransaction`) and answers in Insight's shape (`contrib/deploy/broadcast/broadcast.js`); a deployment with another proxy needs the same rule. See [Sending a Transaction](#sending-a-transaction) |

Fields of a transaction and where they come from:

- `vin[].scriptSig.asm` and `vout[].scriptPubKey.asm` are printed by `insight/asm.rs` in the node's notation, including the hash-type name on signatures in input scripts
- `vout[].scriptPubKey.addresses` and `.type` appear for pay-to-pubkey-hash and pay-to-script-hash only. The index files a pay-to-pubkey output under an address; the node names none, so neither does this layer
- `vout[].spentHeight` is read from the spending transaction's own row, one lookup per spent output
- `type`, `extraPayloadSize`, `extraPayload` and `cbTx` are decoded from the stored raw block
- `txlock` is true when the block is at or below the best ChainLock the daemon knows, or the daemon has seen an InstantSend lock for the transaction
- A transaction still in the mempool has `blockheight: -1` and `confirmations: 0`, neither `blockhash` nor `blocktime`, and the time of the request as `time`, because the node gives none for it. The index is asked first, so a transaction that was just mined and is still in the mempool view shows as mined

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
| `GET /sporks` | ported | The node's `spork show`, read by the live network refresh on its schedule and kept in the node's order. Needs `[live] enable_network`; until the first read the answer is Insight's own `503 Impossible to get Sporks Data` |
| `GET /currency` | served by the deployment, not by hyphend | Insight passes on exchange rates that it fetches from a third party at most every ten minutes. hyphend answers from the chain and makes no outbound request, so this path answers Insight's `404` body here. The reverse proxy in `contrib/deploy` sends it to a small container that does what Insight's controller does (`contrib/deploy/currency/currency.js`); a deployment with another proxy needs the same rule |
| `GET /messages/verify`, `POST /messages/verify` | ported | Computed from the request alone; see [Signed Messages](#signed-messages) |

### Signed Messages

`/messages/verify` takes `address`, `signature` and `message` from the query string, or from the form or JSON body of a POST, where a value of the body goes before the same value of the query string. It answers `{"result":true}` when the signature is that of the message by the key of the address, and `{"result":false}` when it is not. The code is in `insight/message.rs`.

Insight hands the three values to its key library (`Message.verify` of dashcore-lib), and the answer is the library's. Its steps are repeated in its order, each with its refusal:

| Case | Answer |
| --- | --- |
| One of the three values is missing | `400 Missing parameters (expected "address", "signature" and "message"). Code:1` |
| `message` is not text, which a JSON body allows | `400 Unexpected error: Invalid Argument: First argument should be a string. Code:1` |
| `address` or `signature` is empty, or `signature` is not text | `400 Unexpected error: Invalid Argument. Code:1` |
| The library cannot read the address | `400 Unexpected error: <reason>. Code:1`, with the reasons listed under [Addresses](#addresses) |
| The first byte of the signature is not 27 to 34 | `400 Unexpected error: Invalid Argument: Error: i must be 0, 1, 2, or 3. Code:1` |
| The signature has fewer than 33 bytes, or fewer than 65 | The same with `r must be 32 bytes`, or `s must be 32 bytes` |
| No point of the curve has the signature's `r` as its x | `400 Unexpected error: Invalid X. Code:1` |
| The key works out to the point at infinity | `400 Unexpected error: Point cannot be equal to Infinity. Code:1` |
| The key's address is another one, or the address given is a script's | `{"result":false}` |

- The signature is base64 as Node.js reads it: a character outside the alphabet is passed over, and the first `=` ends the text. A `+` sent unescaped in a query string arrives as a blank and is lost that way, in Insight as here
- The address may be of mainnet or of testnet whatever network the daemon follows, because the library knows both. The key's address is formed for the same network
- A signature of 65 bytes may be followed by more; they are ignored. A high `s` is accepted
- The key is not recovered with a library call that refuses numbers out of range. Insight's library reduces `r` and `s` where it uses them, so a signature of such numbers still ends in `false` or in one of the last two refusals; the same arithmetic is done here, on the primitives library's point and scalar operations

### Sending a Transaction

`POST /tx/send` takes a signed transaction as hex in `rawtx`, in a form or a JSON body, and Insight passes it to the node's `sendrawtransaction`. `/tx/sendix` once asked for InstantSend; the node now locks what it can by itself, so the two are one call.

Nothing in hyphend writes to the node, and the container that takes these requests in `contrib/deploy` has no node either. It hands the transaction to DAPI, the API that evonodes serve to the public, whose `broadcastTransaction` ends in the same `sendrawtransaction` on an evonode's Core. That needs no credential and no node of the deployment's own.

What the caller sees is Insight's:

| Case | Answer |
| --- | --- |
| The transaction was taken | `200 {"txid":"<id>"}` as `application/json` |
| The body has no `rawtx` | `400 Missing parameter (expected 'rawtx' a string). Code:1` |
| `rawtx` is not hex, or not a transaction | `400 TX decode failed. Make sure the tx has at least one input.. Code:-22` |
| The node refuses it | `400 <the node's reason>. Code:<the node's code>`, for example `Transaction already in block chain. Code:-27` or `bad-txns-inputs-missingorspent. Code:-25` |
| No DAPI address could be asked | `503` with a sentence, as Insight answers an error without a code |

DAPI does not pass the node's error on as it is. It puts its own words in front of the message (`Transaction already in chain: `, `Transaction is rejected: `, `invalid transaction: `) and replaces the code with a gRPC status, and the two DAPI servers in use sort the codes differently. The container takes the prefix off and restores the code from the message: `-27` for a transaction already in the chain, `-25` for the two reasons the node files under its general transaction error (missing or spent inputs, a fee above the node's maximum), `-26` for every other refusal, and `-22` with the node's sentence when DAPI could not read the transaction.

The container tries up to three addresses for one transaction, starting anywhere in its list. That is safe: an address that took the transaction and then failed leaves it in the mempool, where the next address finds it and answers with its id. A verdict on the transaction is final and no other address is asked. The id an address answers with must be the id of the bytes that were sent.

### WebSocket Events

Insight's host also serves socket.io. Clients join the room `inv` and receive `tx` (`{txid, valueOut, vout: [{address: satoshis}], isRBF, txlock}`), `txlock` (the same for a locked transaction) and `block` (a block hash), and can subscribe to transactions of single addresses. None of this is ported. Hyphen has the same facts on `/api/v1/stream` as server-sent events; a socket.io endpoint that speaks Insight's protocol would be a separate piece of work.

## Known Differences

These are differences in what a client can observe on the ported routes.

- **The tip is the index tip.** Everything is as of the last block Hyphen has indexed, which trails the node by the time one block takes to ingest
- **A mempool transaction is visible on `/tx` and `/rawtx` while the daemon's mempool view holds it.** The view is the window of recent transactions described below for the address routes. A transaction that has left the window, or any with `[live] enable_mempool` off, answers `404` until it is mined. Insight asks the node, which knows its whole mempool
- **`txlock` of a mempool transaction is the state at the time of the request.** Insight keeps what the node said about a transaction until the next block, so one it was first asked for before its InstantSend lock arrived stays `txlock: false` there until it is mined
- **Blocks off the main chain answer `404`**, and `/blocks` lists none. Insight serves an orphaned block with `confirmations: -1` and `isMainChain: false`. Whether its `/blocks` lists one depends on what the node's timestamp index keeps of a block that left the chain, which was not looked into
- **`blockDate` is read in fewer spellings.** Insight gives the text to JavaScript's date parser. Read here are `yyyy-mm-dd`, the same followed by `T`, a time of day and an optional `Z` or offset, and a plain date with blanks around it. The engine's older, lenient parser takes more: `2014-01-19 12:00`, `2014-01-19,`, a year of five digits. Those are answered here as a date that cannot be read, `400 JSON value is not an integer as expected. Code:-1`
- **A time of day without an offset is taken as UTC**, and so is a date with blanks around it. JavaScript reads both as local time, so Insight's answer depends on the time zone of its host, which was not determined
- **`/blocks` reads at most 20,000 blocks for one request** and answers `503 Time range holds more blocks than one request reads here` beyond that. It takes a window of weeks together with a `limit` that cuts nothing to get there; with a `limit` the read stops once the blocks to list are known. Insight has no such limit
- **A block dated more than a day ahead of the blocks that follow it would be missing from `/blocks`.** The window is found from block times, as described under [Blocks of a Day](#blocks-of-a-day). The node refuses a block more than two hours ahead of its own clock, so none is expected
- **Sporks are as old as the last network refresh** (`network_refresh_secs`, fifteen seconds unless set). Insight asks the node on the first request after each block and repeats that answer until the next block
- **`/messages/verify` reads plain values.** Express also builds lists and objects from keys written with brackets (`address[]=`), and a list from a key named twice; here a key with brackets is another name, so the value counts as missing, and of a key named twice the first value is read. A value of a JSON body that is not text is handled as the library handles it, except an object that names a `network` of its own. A character beyond U+FFFF in the signature cuts the decoding short in Node.js; here it is passed over like any other character outside the alphabet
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
- **`/currency` shares one fetch.** The container in `contrib/deploy` lets requests that arrive during a fetch wait for it, gives the fetch ten seconds, and keeps the last rates when the source answers something unreadable. Insight starts a fetch per request while it has no rates, sets no limit, and does not survive an unreadable answer
- **A sent transaction goes to an evonode's Core, not to the Core beside the index.** The container in `contrib/deploy` reaches it through DAPI, so the node that judges the transaction is another one, of another version perhaps, and its wording is what the caller gets. Three things differ from Insight in practice. Insight tells the node to refuse a fee rate above 0.00015 per kB; DAPI passes no limit, so the node's own default applies and a transaction with a very high fee is taken. A refusal the node files under its general error with a reason other than the two named under [Sending a Transaction](#sending-a-transaction) arrives as `-26`, not `-25`. And a transaction can be visible on the network a moment before the index beside hyphend has it
- **Express conveniences are not reproduced**: `ETag` and `304` answers, case-insensitive paths, the optional trailing slash, and the `X-Powered-By` header
- **No rate limiter and no `Cache-Control`.** Insight's limiter (`429`) and its optional cache headers belong to the deployment; the nginx in `contrib/deploy` limits requests
- **A negative `pageNum`** is read as page zero on `/txs?block=`. On `/txs?address=` it does what it does in Insight
- **The unconfirmed fields come from the daemon's mempool view**, which holds the most recent transactions (`[live] recent_mempool_txs`, 250 by default), not the whole mempool, and is empty with `[live] enable_mempool` off. `ts` and the order of mempool entries follow the time the daemon first saw a transaction. A transaction that is in the view and already indexed counts as mined
- **A spend by a mempool transaction is not shown on the output it spends.** Insight prints the spender in `spentTxId` with `spentHeight: -1`; here the three fields stay `null` until the spender is mined. The address routes do leave such an output out of the unspent lists
- **Long histories are refused.** The index pages by cursor, so an offset deep into one address, or a request for several addresses, reads every row before it. A request that would read more than 50,000 history rows answers `503 Address has more history than one request reads here`; one that would read more than 100,000 unspent outputs answers `503 Address has more unspent outputs than one request reads here`. Insight has neither limit
- **`/utxopage` with a window the node service refuses answers `503`** with the assertion's text (`from` equal to `to`, or `fromHeight` not below `toHeight`). No answer of Insight's is recorded for these windows
- **A POST without a usable `addrs` answers `500` with one line**, such as `TypeError: Cannot read properties of undefined (reading 'split')`. Insight's handler throws there and Express prints a page with the stack trace. A body that is not JSON answers `400`, one above 100 kB `413`, likewise with one line
- **An address with a character outside Latin-1** is always `Checksum mismatch`. Insight's decoder does not refuse such a character; it decodes garbage, which for a string of a few characters can fail the length test first
- **The body of a GET request is ignored**, and a compressed request body is not unpacked. Insight reads `addrs`, the paging options and the three values of `/messages/verify` from either

Not yet compared with the node, because no recorded answer covers them: the names of uncommon script opcodes; `vin[].addr` for an input that spends a pay-to-pubkey output; a trigger on the governance routes (none existed when the answers were recorded; what is served follows from Insight's code); a mempool transaction on the address routes, and one that is a special transaction or spends another mempool transaction's output (the one recorded is a plain payment of mined outputs); two unspent outputs of one address at the same height; the heap sort the node's sort falls back to on input built to defeat it; on `/blocks`, a `limit` that is zero, negative or no number, a bound that does not fit 32 bits, and two blocks of one height; and on `/messages/verify`, every refusal but the four that were recorded (the others follow a model of the library that gives the recorded answers).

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
- `/blocks` is checked where block times are out of step with heights, in the first hour of mainnet. The sixty newest blocks up to the time of block 100 were recorded, and then the same window cut to 32 and to 3 blocks. The tests rebuild the index rows from the first answer and expect the other two byte for byte: among 32, block 68 stands in for block 70, and the three are 100, 98 and 97. Three blocks share one second there, so the cuts also pin the order of equal times, which was read from the node's sources. Further recordings, each expected byte for byte: the two newest blocks of 2014-01-19 out of its hundred newest; the three newest of 2026-12-07 with their pools, the coinbase of each read from the block as the service served it raw; a request without a date, at the time it was made, where the coinbase scripts are stand-ins that carry each pool's tag; the empty window that ends at the genesis block's own second; and the two refusals of a bad date
- A made-up chain of 6,000 blocks, some dated early and some sharing a time, is listed through windows of several kinds and compared with a plain sort of all its blocks; one of 60,000 blocks shows that a day near the start of the chain costs fewer than 2,500 block rows, not the chain
- `/messages/verify` starts from nine recorded answers: the key library's own test vector, the same against another address and with a callback, a request without the values, an uncompressed key posted as a form, a compressed key with a message outside ASCII posted as JSON, an address with a bad checksum, and three signatures the library refuses or wraps round. A step-by-step model of the library, written in Python from its sources, gives the recorded answers. `fixtures/message-verify-model.json` holds 32 cases with the model's answers, seven of them recorded, among them numbers no signer produces, and one test expects them all
- `/sporks` is the recorded answer, plain and wrapped in a callback
- A transaction was recorded on `/tx` and `/rawtx` while it waited in the mempool. The tests rebuild the mempool view's row from the two answers and expect both back byte for byte, with the recorded moment in place of `time`
- Sending was recorded on both sides at once. Four requests that change nothing were sent to `insight.dash.org` and, through DAPI, to a mainnet evonode in the same minute: no `rawtx`, bytes that are no transaction, a mined transaction with an unspent output, and a mined transaction whose outputs are all spent. The container's tests (`contrib/deploy/broadcast/broadcast.test.js`, run with `node --test`) give it the evonode's recorded answers and expect Insight's recorded bodies. The container was then run against each seed address of mainnet and testnet with a mined transaction. A transaction that is taken was not sent to a live network: that answer, the newer DAPI server's wording and the passing over of a failed address are tested against stand-ins

What the tests cannot show is that the index rows Hyphen builds from a real chain are the rows the tests assume. That needs a synced instance next to an Insight host and a comparison of the two over a list of paths.

## Remaining Work

In the order a drop-in replacement needs it:

1. **Compare against a synced instance**, and keep the comparison as a script that can be rerun before a release
2. **Address reads by offset.** The address routes walk the index's cursors to reach an offset and read every history row to merge several addresses. A read of `address_txs` by offset, a count of distinct transactions over several addresses, and a merged read would remove the row limits under [Known Differences](#known-differences) and most of the cost
3. **A transaction sent for real through the container**, on testnet, to see the answer of a transaction that is taken on a live network
4. **The remaining special-transaction objects**, each checked against a recorded answer of its type
5. **Of governance** `/gobject/check`, `/gobject/deserialize` and `/gobject/submit`. The last is a write to the node for which DAPI has no call
6. **The socket.io events**, if any client still depends on them
7. **A read of blocks by time.** `/blocks` finds its window on height and reads two days of block rows for one day. A read on `idx_blocks_time` in `hyphen-db`, ordered as the node orders its timestamp index, would do it in one query and remove the row limit and the assumption about block times under [Known Differences](#known-differences). The coinbase script on the block row would save the two reads per block for `poolInfo`
8. **`spentHeight` in one read.** `hyphen-db` knows the spend height of an output; carrying it on the output row would save a lookup per spent output
9. **A message digest from the primitives library.** `/messages/verify` hashes the signed message with the hash library the primitives crates are built on, because they keep their own function for it private. Once they export it, the daemon's direct dependency on `bitcoin_hashes` can go
