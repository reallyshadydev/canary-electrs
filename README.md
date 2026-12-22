# canary-electrs

An Electrum server for [Canary](https://github.com/CrimsonLuckyLabs/Canary-Coin), forked from [romanz/electrs](https://github.com/romanz/electrs).

It reads blocks from a local Canary node over JSON-RPC, indexes every address, and answers Electrum-protocol queries: balances, history, unspent outputs, headers, merkle proofs, mempool and broadcasts. The index is a single [redb](https://github.com/cberner/redb) file and follows reorgs block by block.

## What changed from electrs

electrs is built for Bitcoin, and Canary differs in every layer below the Electrum protocol. Kept: the Electrum server, request handling, subscriptions, metrics and signals. Replaced:

| Part | electrs | canary-electrs |
|---|---|---|
| Block source | bitcoind REST/p2p | Canary node `getblock <hash> 0` |
| Transactions | Bitcoin encoding | `canary-consensus` `Block`/`Tx` |
| Script hash | SHA-256 of scriptPubKey | SHA-256 of the lowercase address text |
| Hash display | byte-reversed | plain hex, as the Canary node shows it |
| Merkle tree | double SHA-256, odd levels copy the last hash | SHA3 `canary-merkle-v1`, odd levels padded with the zero hash |
| Headers | 80 bytes | variable length (they carry the proof vector) |
| Database | RocksDB | redb, with per-block undo data for reorgs |

The node needs the raw `getblock` RPC from [Canary-Coin PR #29](https://github.com/CrimsonLuckyLabs/Canary-Coin/pull/29). Without it, canary-electrs stops with a message that says so.

## Build

```sh
cargo build --release
```

Rust 1.85 or newer and a C compiler (Canary's Falcon code is C). The binary is `target/release/canary-electrs`.

## Run

```sh
canary-electrs --network mainnet --daemon-dir ~/.canary --db-dir ~/.canary-electrs/db
```

| Option | Default |
|---|---|
| `--network` | `mainnet` (also `testnet`, `devnet`) |
| `--daemon-dir` | `~/.canary`, where the node writes `rpc.cookie` |
| `--cookie-file` | `<daemon-dir>/rpc.cookie` |
| `--daemon-rpc-addr` | `127.0.0.1:18621` mainnet, `:18521` testnet, `:18421` devnet |
| `--electrum-rpc-addr` | `127.0.0.1:50021` mainnet, `:50121` testnet, `:50221` devnet |
| `--monitoring-addr` | `127.0.0.1:4234` (Prometheus) |
| `--db-dir` | `./db` (a folder per network is made inside) |

Options can also go in `~/.canary-electrs/config.toml` or `/etc/canary-electrs/config.toml`, or in `ELECTRS_*` environment variables. `--help` lists them all.

The Electrum port binds to localhost by default. It speaks plain TCP: put TLS in front of it (for example stunnel or nginx `stream`) before exposing it.

## Protocol

Electrum protocol 1.4 methods, with these Canary rules:

- **Script hash**: `sha256(address.lower())`, as hex. In Python: `hashlib.sha256(addr.lower().encode()).hexdigest()`. Outputs without an address (notes, null outputs) are not indexed by script hash.
- **Amounts** are in feathers (1 CANARY = 100,000,000 feathers). `blockchain.relayfee` and `blockchain.estimatefee` are CANARY per kB. Canary has no fee estimator, so `estimatefee` returns the node's relay fee.
- **Headers** are hex of the encoded Canary header, proof vector included. `blockchain.block.headers` returns a `headers` list as well as `hex` (the same headers back to back), since lengths vary.
- **Merkle proofs**: each parent is `SHA3("canary-merkle-v1", left || right)`; a level with an odd count is padded with 32 zero bytes. `blockchain.transaction.get_merkle` returns the sibling hashes from the leaf up, and `pos`.
- `blockchain.transaction.get` with `verbose` returns `hex`, `blockhash`, `height` and `confirmations`.
- `blockchain.transaction.broadcast_package` is not supported (the node has no package relay).

Extra methods that take an address instead of a script hash:

- `blockchain.address.get_balance`, `get_history`, `listunspent`, `subscribe`
- `blockchain.address.get_scripthash`: the script hash of an address

Example:

```sh
echo '{"id":1,"method":"blockchain.address.get_balance","params":["canary1..."]}' | nc 127.0.0.1 50021
```

## Block explorer

`explorer/` is a small web explorer on top of canary-electrs: blocks, transactions (inputs with addresses, what spent each output), address pages with balance and history, mempool, and a search box.

- canary-electrs answers read-only `canary.*` methods for it: `canary.tip`, `canary.overview`, `canary.blocks [start, count]`, `canary.block <height|hash>`, `canary.tx <txid>`, `canary.txs [offset]`, `canary.address <address> [offset, limit]`, `canary.mempool`, `canary.miners [window]`, `canary.richlist [limit]`, `canary.chart days|blocks [count]`, `canary.search <text>`.
- For these it keeps three extra tables: per-block stats (size, fees, volume, payout address), confirmed non-coinbase transactions, and the address text of each script hash. An index made by an older version fills them in once, a batch at a time, after it reaches the tip.
- `--node-explorer host:port` points the web server at a Canary node started with `--explorer host:port`, for supply, the canary alarm, honeypot bounties and the hashrate estimate. `--labels file.json` names known addresses (`{"canary1…": "name"}`).
- `explorer/canary_explorer.py` (Python 3.8+, standard library only) serves the pages and a JSON API under `/api/`. It talks only to electrs, never to a node, and holds no credentials. It rate-limits each client IP, caches for a few seconds, and sends a strict Content-Security-Policy.

```sh
python3 explorer/canary_explorer.py --listen 127.0.0.1:8095 --electrum 127.0.0.1:50021
```

Behind nginx, pass `--trust-proxy` and set `X-Real-IP` so rate limits apply per visitor.

## Tests

```sh
cargo test
```

`tests/devnet.rs` starts real Canary devnet nodes and checks the whole path: indexing, mempool, confirmation, merkle proofs against the header, subscriptions, and a six-block reorg.

## License

MIT, as electrs. See [LICENSE](LICENSE).
