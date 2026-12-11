# socket.io client, as the Insight service serves it

A socket.io server hands its own client to browsers at
`/socket.io/socket.io.js`, with the source map beside it. The Insight UI
loads the script from there, so the daemon has to serve it too
(`../client.rs`).

The two files are copied unchanged from the npm package
`socket.io-client@2.5.0`:

| File | In the package | SHA-256 |
|---|---|---|
| `socket.io.js` | `dist/socket.io.js` | `6b0e1b2a58b31c81112c8312779f4543fa065c8fa004363db05e7a8d76f12673` |
| `socket.io.js.map` | `dist/socket.io.js.map` | `be5f072a493dda53eec4a2e5afc375d0a49fc63db4bdfedda735a4e9d16873bf` |

`socket.io.js` is byte for byte what `https://insight.dash.org/socket.io/socket.io.js`
answered on 2026-12-09 (entity tag `"2.5.0"`).

They are third-party code under the MIT licence in `LICENSE`, not part of
the daemon's own sources. Do not edit them: a client that checks the entity
tag expects the release it names.
