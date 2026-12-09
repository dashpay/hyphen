# Docker Compose Deployment

Production deployment for the Hyphen block explorer.

## Architecture

Seven containers run across ten Docker networks. Six are internal;
`net-edge` carries the published ports, `net-p2p` gives the Core node
its outbound peer-to-peer connections, `net-rates` gives the currency
container its one outbound request and `net-dapi` gives the broadcast
container its way to DAPI. Only the nginx container exposes ports to the
host.

| Network         | Members           | Purpose                             |
| --------------- | ----------------- | ----------------------------------- |
| `net-edge`      | nginx             | Published HTTP and HTTPS ports      |
| `net-p2p`       | dashd             | Core peer-to-peer connections       |
| `net-rates`     | currency          | Outbound request for exchange rates |
| `net-dapi`      | broadcast         | Outbound requests to DAPI           |
| `net-dash`      | dashd, hyphend    | Core node RPC and ZMQ               |
| `net-db`        | postgres, hyphend | Database access                     |
| `net-api`       | hyphend, nginx    | API reverse proxy                   |
| `net-web`       | webui, nginx      | Frontend reverse proxy              |
| `net-currency`  | currency, nginx   | Exchange-rate reverse proxy         |
| `net-broadcast` | broadcast, nginx  | Transaction reverse proxy           |

The nginx container applies rate limiting and security headers, and
proxies requests to the appropriate backend. hyphend sets the CORS headers
itself. The webui is a static SvelteKit build served by an internal nginx
instance (`nginx/static.conf`), together with its runtime configuration at
`/webui.conf`; API calls from the browser reach hyphend through the public
URL via the proxy.

## Insight-compatible API

hyphend also serves a port of the Insight API under `/insight-api`
(`contrib/doc/insight-api.md`). The proxy passes that path to hyphend with
rules of its own: every method is let through, because some Insight routes
take POST and Insight answers the rest itself; a request body may be up to
100 kB; and the explorer's security headers are replaced by one that lets
other sites load the answers, which is what clients of that API do.

Insight's host also serves socket.io, at `/socket.io/` at the root of the
site, and the Insight UI and other clients load the client script from
there and listen for transactions and blocks. hyphend serves that endpoint
too, with `[live] enable_stream = true` (the example configuration has it
on; without it the path answers `404`). The proxy passes it with these
rules: every method is let through, because the polling transport sends
with POST; a websocket handshake is passed on as one; a request body may
be up to one megabyte; responses are not buffered and a connection may
stay open for an hour, since a poll is held until there is something to
send; and other sites may load from it, as with `/insight-api`. The
requests count against the API's rate limit: a client on a websocket makes
few, a client on polling one per event it hears.

Two things are not hyphend's: exchange rates and sending a transaction.

Insight's `/insight-api/currency` passes on
exchange rates that it fetches from a third party
(`https://www.dashcentral.org/api/v1/public`), and hyphend has no route to
the internet. The `currency` container (`currency/currency.js`, a single
file for the stock Node image) fetches them at most every ten minutes and
answers that path in Insight's shape; when the source fails it serves the
last rates it has, and zeros before the first success, as Insight does.
`CURRENCY_SOURCE_URL` and `CURRENCY_REFRESH_MINUTES` in its environment
change the source and the interval. A deployment that does not want the
outbound request can remove the container; the path then answers `502`.

Insight's `POST /insight-api/tx/send` and `/tx/sendix` hand a signed
transaction to the node, and hyphend never writes to the node. The
`broadcast` container (`broadcast/broadcast.js`, again a single file for
the stock Node image) takes those two requests and hands the transaction
to the network through DAPI, the API evonodes serve to the public. It
answers as Insight does: `{"txid":"..."}`, or the node's own message and
code as `400 <message>. Code:<n>`, which it restores from DAPI's wording.
It holds no key and no credential, and cannot reach hyphend, the database
or the Core node. Under any other method the two paths stay hyphend's.

It starts from the seed evonodes of the network named by `HYPHEN_NETWORK`
and tries up to three addresses for one transaction.
`DAPI_ADDRESSES` in `.env` replaces the list with addresses of your own,
separated by commas (for example `https://203.0.113.7:443`); each needs a
certificate that Node accepts. A deployment that should not send
transactions can remove the container; `POST` on the two paths then
answers `502`. `node --test contrib/deploy/broadcast/broadcast.test.js`
runs its tests.

## Requirements

Hyphen indexes the whole chain into PostgreSQL. On mainnet the database
grows to about 430 GB and the Core node with `txindex` needs about 60 GB
more; testnet needs about 40 GB in all. The first sync is bounded by
database I/O, so local SSD or NVMe storage and enough memory to cache
PostgreSQL's working set make a large difference. PostgreSQL starts with
its small default settings; the commented `command` on the postgres service
shows the ones to raise for a full mainnet sync.

## Nginx configuration

The nginx configuration is split to avoid duplication between
environments. All proxy rules, rate limiting, security headers, and bot
protection live in shared snippets included by both the local and
production configs:

| File                        | Purpose                                             |
| --------------------------- | --------------------------------------------------- |
| `nginx/include/http.conf`   | Rate limit zones, bot map, log format (http-level)  |
| `nginx/include/server.conf` | Headers, compression, locations (server-level)      |
| `nginx/hyphen.conf`         | Local: plaintext HTTP, includes shared snippets     |
| `nginx/tls.conf`            | Production: adds TLS via SWAG, HSTS, HTTPS redirect |
| `nginx/static.conf`         | Webui container: static files and `/webui.conf`     |

Editing the shared includes changes behaviour in both environments.
The only differences between local and production are TLS termination,
HSTS and the HTTPS redirect.

## Production setup

Run every command below from this directory, `contrib/deploy`.

1. **Configure the domain.**

   Copy the example environment file and set the public domain and contact
   email used for TLS certificate issuance, the PostgreSQL password, and
   the network:

   ```sh
   cp .env.example .env
   ```

   ```env
   HYPHEN_DOMAIN=explorer.yourdomain.com
   HYPHEN_EMAIL=admin@yourdomain.com
   POSTGRES_PASSWORD=change-me
   HYPHEN_NETWORK=mainnet
   ```

   `docker-compose.yml` interpolates these values into the containers.

2. **Create the configuration files.**

   ```sh
   cp dash.conf.example dash.conf
   cp hyphen.conf.example hyphen.conf
   ```

   Change the RPC credentials in both files so they match, and put the
   PostgreSQL password from `.env` into the `[db.client]` URL in
   `hyphen.conf`. Do this before the first start: PostgreSQL sets its
   password only when it creates its data volume. `.env`, `dash.conf` and
   `hyphen.conf` are gitignored.

   Core accepts RPC from any address (`rpcallowip=0.0.0.0/0`). That relies on
   its ports staying unpublished and on the RPC password; keep both that way.

3. **Build and start:**

   ```sh
   docker compose up -d --build
   ```

   The `--build` flag rebuilds the `hyphend` and `webui` images from the
   current repository checkout so that the deployed version always reflects
   the working tree. SWAG handles TLS certificate issuance automatically.

4. **Verify.**

   ```sh
   docker compose logs -f hyphend
   docker compose logs -f dashd
   ```

## Local development

`docker-compose.local.yml` runs the stack locally without TLS. It
replaces the SWAG container with plain nginx using `nginx/hyphen.conf`,
which includes the same shared snippets as production. Create `.env`,
`dash.conf` and `hyphen.conf` as above, then from this directory:

```sh
docker compose -f docker-compose.yml -f docker-compose.local.yml up -d --build
```

The explorer is available at `http://localhost` with the API at
`http://localhost/api/` and directly at `http://127.0.0.1:3080`.

## Testnet

The files default to mainnet. For testnet:

- `dash.conf`: add `testnet=1` at the top, and move `rpcbind=0.0.0.0` under
  a `[test]` section at the end, since Core reads that option per network.
- `hyphen.conf`: point both Core URLs at port `19998`, and use the testnet
  values noted above `[db.layout]` and `chainlock_start_block = 78800`.
- `.env`: set `HYPHEN_NETWORK=testnet`, which serves `webui/testnet.conf`.

The `[db.layout]` values are recorded on first start, so a database synced
for one network cannot be reused for the other.

## Rebuilding after code changes

```sh
docker compose build hyphend webui
docker compose up -d hyphend webui
```

## Configuration reference

| File                      | Mounted at                           | Format |
| ------------------------- | ------------------------------------ | ------ |
| `hyphen.conf`             | hyphend `/data/hyphen.conf`          | TOML   |
| `dash.conf`               | dashd `/home/dash/.dashcore/dash.conf` | INI  |
| `webui/<network>.conf`    | webui `/etc/hyphen/webui.conf`       | TOML   |
| `nginx/static.conf`       | webui `/etc/nginx/conf.d/default.conf` | nginx |
| `nginx/`                  | `/etc/nginx/hyphen/` (both profiles) | nginx  |
| `currency/currency.js`    | currency `/srv/currency.js`          | JavaScript |
| `broadcast/broadcast.js`  | broadcast `/srv/broadcast.js`        | JavaScript |
| `.env`                    | Interpolated by `docker-compose.yml` |        |

## Network segmentation

Each container is attached only to the networks it requires:

- **dashd** is on `net-dash`, where only hyphend can reach it, and on
  `net-p2p`, which gives Core outbound access to its peers.
- **postgres** is on `net-db` and can only communicate with hyphend.
- **hyphend** is on `net-dash`, `net-db`, and `net-api`; it reaches the
  Core node, the database, and is reachable by nginx for API proxying.
- **webui** is on `net-web` and can only communicate with nginx.
- **currency** is on `net-rates`, for its outbound request, and on
  `net-currency`, where only nginx can reach it. It cannot reach hyphend,
  the database or the Core node.
- **broadcast** is on `net-dapi`, for its requests to DAPI, and on
  `net-broadcast`, where only nginx can reach it. It cannot reach hyphend,
  the database or the Core node either.
- **nginx** is on `net-api`, `net-web`, `net-currency` and `net-broadcast`, and on
  `net-edge` for the host-exposed ports that carry external traffic.
