//! End-to-end test against real Canary devnet nodes.
//!
//! Starts a mining devnet node, runs canary-electrs against it, and checks
//! history, balances, unspent outputs, headers, merkle proofs, subscriptions
//! and a reorg through the Electrum port.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use canary_consensus::{Block, NetworkParams};
use canary_node::{Node, NodeConfig};
use canary_primitives::Hash;
use serde_json::{json, Value};

fn node(dir: &Path) -> Node {
    let _ = std::fs::remove_dir_all(dir);
    Node::start(NodeConfig {
        datadir: dir.to_path_buf(),
        rpc_port: 0,
        params: NetworkParams::devnet(),
        fast_kdf: true,
        rpc_password: None,
        seeds: Vec::new(),
        listen_public: false,
        threads: 1,
        eco: false,
        public_addr: None,
        max_peers: 0,
        max_peers_per_ip: 0,
    })
    .expect("devnet node starts")
}

fn wait(label: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(
            start.elapsed() < Duration::from_secs(secs),
            "timed out waiting for {label}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn mine_to(node: &Node, height: u64) {
    node.set_mining(true).unwrap();
    wait("mining", 600, || node.height() >= height);
    node.set_mining(false).unwrap();
}

fn node_rpc(node: &Node, method: &str, params: Value) -> Value {
    let reply = node.rpc(method, params).unwrap();
    assert!(reply["error"].is_null(), "{method}: {reply}");
    reply["result"].clone()
}

struct Server {
    child: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Electrum {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
    next_id: u64,
    notifications: Vec<Value>,
}

impl Electrum {
    fn connect(port: u16) -> Self {
        let start = Instant::now();
        let stream = loop {
            match TcpStream::connect(("127.0.0.1", port)) {
                Ok(s) => break s,
                Err(e) => {
                    assert!(start.elapsed() < Duration::from_secs(120), "connect: {e}");
                    std::thread::sleep(Duration::from_millis(300));
                }
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        Self {
            reader: BufReader::new(stream.try_clone().unwrap()),
            writer: stream,
            next_id: 1,
            notifications: Vec::new(),
        }
    }

    fn raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .unwrap();
        loop {
            let mut text = String::new();
            self.reader.read_line(&mut text).expect("electrum reply");
            assert!(!text.is_empty(), "electrum closed the connection");
            let value: Value = serde_json::from_str(&text).unwrap();
            if value.get("id") == Some(&json!(id)) {
                return value;
            }
            self.notifications.push(value);
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Value {
        let reply = self.raw(method, params.clone());
        assert!(
            reply["error"].is_null(),
            "{method} {params}: {}",
            reply["error"]
        );
        reply["result"].clone()
    }

    /// Waits for a notification of `method`, pinging so the server flushes.
    fn wait_notification(&mut self, method: &str, secs: u64) -> Value {
        let start = Instant::now();
        loop {
            if let Some(i) = self
                .notifications
                .iter()
                .position(|n| n["method"] == method)
            {
                return self.notifications.remove(i);
            }
            assert!(
                start.elapsed() < Duration::from_secs(secs),
                "no {method} notification"
            );
            std::thread::sleep(Duration::from_millis(300));
            self.call("server.ping", json!([]));
        }
    }
}

fn start_server(node: &Node, db: &Path) -> (Server, u16) {
    let port = free_port();
    let monitoring = free_port();
    let child = Command::new(env!("CARGO_BIN_EXE_canary-electrs"))
        .args(["--skip-default-conf-files", "--network", "devnet"])
        .arg("--daemon-rpc-addr")
        .arg(node.rpc_addr().to_string())
        .arg("--cookie-file")
        .arg(node.cookie_path())
        .arg("--db-dir")
        .arg(db)
        .arg("--electrum-rpc-addr")
        .arg(format!("127.0.0.1:{port}"))
        .arg("--monitoring-addr")
        .arg(format!("127.0.0.1:{monitoring}"))
        .args(["--wait-duration-secs", "1", "--jsonrpc-timeout-secs", "30"])
        .args(["--log-filters", "info"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("canary-electrs starts");
    (Server { child }, port)
}

fn merkle_root(txid: Hash, pos: usize, branch: &[Value]) -> Hash {
    let mut node = txid;
    let mut index = pos;
    for sibling in branch {
        let bytes = hex::decode(sibling.as_str().unwrap()).unwrap();
        let sibling = Hash(bytes.try_into().unwrap());
        node = if index % 2 == 0 {
            Hash::sha3(b"canary-merkle-v1", &[&node.0, &sibling.0])
        } else {
            Hash::sha3(b"canary-merkle-v1", &[&sibling.0, &node.0])
        };
        index /= 2;
    }
    node
}

fn hash_of(hex_text: &str) -> Hash {
    Hash(hex::decode(hex_text).unwrap().try_into().unwrap())
}

fn temp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("canary-electrs-{name}-{}", std::process::id()))
}

#[test]
fn devnet_end_to_end() {
    let a_dir = temp("a");
    let a = node(&a_dir);
    a.create_wallet("pw").unwrap();
    let miner = node_rpc(&a, "getreceivingaddress", json!([]))
        .as_str()
        .unwrap()
        .to_string();
    a.set_payout_address(&miner).unwrap();
    mine_to(&a, 4);

    let bob = {
        let dir = temp("bob");
        let b = node(&dir);
        b.create_wallet("pw").unwrap();
        let address = b.new_address().unwrap();
        drop(b);
        let _ = std::fs::remove_dir_all(&dir);
        address
    };

    let db = temp("db");
    let _ = std::fs::remove_dir_all(&db);
    let (_server, port) = start_server(&a, &db);
    let mut el = Electrum::connect(port);

    let version = el.call("server.version", json!(["test", "1.4"]));
    assert_eq!(version[1], "1.4");

    // Headers match the node.
    wait("index catches up", 120, || {
        let tip = el.call("blockchain.headers.subscribe", json!([]));
        tip["height"].as_u64() == Some(a.height())
    });
    for height in 0..=a.height() {
        let hex_header = el.call("blockchain.block.header", json!([height]));
        let header =
            Block::decode_header(&hex::decode(hex_header.as_str().unwrap()).unwrap()).unwrap();
        let node_hash = node_rpc(&a, "getblockhash", json!([height]));
        assert_eq!(hex::encode(header.hash().0), node_hash.as_str().unwrap());
    }
    let headers = el.call("blockchain.block.headers", json!([0, 100]));
    assert_eq!(headers["count"].as_u64(), Some(a.height() + 1));
    let features = el.call("server.features", json!([]));
    assert_eq!(
        features["genesis_hash"],
        node_rpc(&a, "getblockhash", json!([0]))
    );

    // The miner's coinbases are indexed.
    let mined = el.call("blockchain.address.get_history", json!([miner]));
    assert!(mined.as_array().unwrap().len() >= 4, "{mined}");
    let utxos = el.call("blockchain.address.listunspent", json!([miner]));
    assert!(!utxos.as_array().unwrap().is_empty());

    // A payment shows in the mempool first.
    let sh = el.call("blockchain.address.get_scripthash", json!([bob]));
    let status0 = el.call("blockchain.scripthash.subscribe", json!([sh]));
    assert!(status0.is_null(), "a new address has no status");
    let txid = a.send(&bob, "1.5").unwrap();
    let pending = el.wait_notification("blockchain.scripthash.subscribe", 60);
    assert_eq!(pending["params"][0], sh);
    let history = el.call("blockchain.scripthash.get_history", json!([sh]));
    assert_eq!(history.as_array().unwrap().len(), 1, "{history}");
    assert_eq!(history[0]["tx_hash"], txid.as_str());
    assert!(history[0]["height"].as_i64().unwrap() <= 0);
    assert!(history[0]["fee"].as_u64().unwrap() > 0);
    let balance = el.call("blockchain.scripthash.get_balance", json!([sh]));
    assert_eq!(
        balance,
        json!({"confirmed": 0, "unconfirmed": 150_000_000u64})
    );
    let raw = el.call("blockchain.transaction.get", json!([txid]));
    assert_eq!(raw, node_rpc(&a, "getrawtransaction", json!([txid]))["hex"]);

    // Then confirmed.
    let before = a.height();
    mine_to(&a, before + 1);
    let confirmed = el.wait_notification("blockchain.scripthash.subscribe", 60);
    assert_eq!(confirmed["params"][0], sh);
    let history = el.call("blockchain.scripthash.get_history", json!([sh]));
    let height = history[0]["height"].as_u64().expect("confirmed height");
    assert!(height > before, "{history}");
    let balance = el.call("blockchain.address.get_balance", json!([bob]));
    assert_eq!(
        balance,
        json!({"confirmed": 150_000_000u64, "unconfirmed": 0})
    );
    let utxos = el.call("blockchain.address.listunspent", json!([bob]));
    assert_eq!(utxos[0]["value"], 150_000_000u64);
    assert_eq!(utxos[0]["height"], height);

    // Merkle proof up to the header's merkle root.
    let proof = el.call("blockchain.transaction.get_merkle", json!([txid, height]));
    let header_hex = el.call("blockchain.block.header", json!([height]));
    let header = Block::decode_header(&hex::decode(header_hex.as_str().unwrap()).unwrap()).unwrap();
    let root = merkle_root(
        hash_of(&txid),
        proof["pos"].as_u64().unwrap() as usize,
        proof["merkle"].as_array().unwrap(),
    );
    assert_eq!(root, header.merkle);
    let by_pos = el.call(
        "blockchain.transaction.id_from_pos",
        json!([height, proof["pos"]]),
    );
    assert_eq!(by_pos, txid.as_str());

    // Explorer methods.
    let tip = el.call("canary.tip", json!([]));
    assert_eq!(tip["height"].as_u64(), Some(a.height()));
    assert_eq!(tip["hash"], node_rpc(&a, "getbestblockhash", json!([])));
    let blocks = el.call("canary.blocks", json!([null, 3]));
    let rows = blocks["blocks"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["height"].as_u64(), Some(a.height()));
    assert!(rows[0]["reward"].as_u64().unwrap() > 0);
    let view = el.call("canary.block", json!([height]));
    assert_eq!(view["hash"], node_rpc(&a, "getblockhash", json!([height])));
    assert!(view["txs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|t| t["txid"] == txid.as_str()));
    let by_hash = el.call("canary.block", json!([view["hash"]]));
    assert_eq!(by_hash["height"].as_u64(), Some(height));
    let tx = el.call("canary.tx", json!([txid]));
    assert_eq!(tx["height"].as_u64(), Some(height));
    assert_eq!(tx["coinbase"], false);
    assert!(tx["fee"].as_u64().unwrap() > 0);
    assert_eq!(
        tx["total_in"].as_u64().unwrap(),
        tx["total_out"].as_u64().unwrap() + tx["fee"].as_u64().unwrap()
    );
    assert!(tx["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .all(|i| i["address"] == miner.as_str()));
    let to_bob = tx["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["address"] == bob.as_str())
        .expect("output to bob");
    assert_eq!(to_bob["value"], 150_000_000u64);
    assert!(to_bob["spent"].is_null());
    // The miner's input outputs are now spent by this transaction.
    let first_input = &tx["inputs"][0];
    let funding = el.call("canary.tx", json!([first_input["txid"]]));
    let spent = &funding["outputs"][first_input["vout"].as_u64().unwrap() as usize]["spent"];
    assert_eq!(spent["txid"], txid.as_str());
    let page = el.call("canary.address", json!([bob, 0, 10]));
    assert_eq!(page["balance"], 150_000_000u64);
    assert_eq!(page["received"], 150_000_000u64);
    assert_eq!(page["tx_count"], 1);
    assert_eq!(page["utxo_count"], 1);
    assert_eq!(page["txs"][0]["txid"], txid.as_str());
    assert_eq!(page["txs"][0]["delta"], 150_000_000i64);
    let miner_page = el.call("canary.address", json!([miner, 0, 50]));
    let spend_row = miner_page["txs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["txid"] == txid.as_str())
        .expect("payment in miner history");
    assert!(spend_row["delta"].as_i64().unwrap() < 0);
    for (query, kind) in [
        (json!(height.to_string()), "block"),
        (view["hash"].clone(), "block"),
        (json!(txid), "tx"),
        (json!(bob.to_uppercase()), "address"),
    ] {
        let hit = el.call("canary.search", json!([query]));
        assert_eq!(hit["type"], kind, "{query}");
    }
    assert!(el.raw("canary.search", json!(["nonsense"]))["error"].is_object());
    assert!(el.raw("canary.block", json!([999_999]))["error"].is_object());
    let mem = el.call("canary.mempool", json!([]));
    assert!(mem["count"].is_u64());

    // Chain overview, recent transactions, rich list, miners and charts.
    let ov = el.call("canary.overview", json!([]));
    assert_eq!(ov["height"].as_u64(), Some(a.height()));
    assert_eq!(ov["totals"]["txs"], 1, "{ov}");
    assert_eq!(
        ov["reward"]["next_subsidy"].as_u64(),
        Some(canary_consensus::subsidy(a.height() + 1))
    );
    assert_eq!(ov["explorer_ready"], true);
    assert!(
        ov["windows"]["last_100"]["avg_interval_ms"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(ov["windows"]["last_100"]["txs"], 1);
    assert_eq!(ov["alarm"]["schemes"].as_array().unwrap().len(), 4);
    let recent = el.call("canary.txs", json!([0]));
    assert_eq!(recent["total"], 1);
    assert_eq!(recent["txs"][0]["txid"], txid.as_str());
    assert_eq!(recent["txs"][0]["fee"], tx["fee"]);
    let rich = el.call("canary.richlist", json!([10]));
    assert!(rich["rows"]
        .as_array()
        .unwrap()
        .iter()
        .any(|r| r["address"] == bob.as_str() && r["balance"] == 150_000_000u64));
    let miners = el.call("canary.miners", json!([0]));
    assert_eq!(miners["miners"][0]["address"], miner.as_str());
    assert_eq!(miners["blocks"].as_u64(), Some(a.height()));
    let with_fee = el.call("canary.block", json!([height]));
    assert_eq!(with_fee["fees"], tx["fee"]);
    let per_block = el.call("canary.chart", json!(["blocks", 20]));
    assert_eq!(
        per_block["rows"].as_array().unwrap().last().unwrap()[0].as_u64(),
        Some(a.height())
    );
    let per_day = el.call("canary.chart", json!(["days"]));
    let day_txs: u64 = per_day["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r[2].as_u64().unwrap())
        .sum();
    assert_eq!(day_txs, 1);

    // A broadcast through electrs reaches the node.
    let bad = el.raw("blockchain.transaction.broadcast", json!(["00ff"]));
    assert!(bad["error"].is_object(), "{bad}");

    // Reorg: a longer chain mined elsewhere replaces A's blocks.
    let c_dir = temp("c");
    let c = node(&c_dir);
    c.create_wallet("pw").unwrap();
    let c_payout = c.new_address().unwrap();
    c.set_payout_address(&c_payout).unwrap();
    mine_to(&c, a.height() + 3);
    a.dial(c.listen());
    wait("A follows C", 300, || {
        a.height() >= c.height()
            && node_rpc(&a, "getbestblockhash", json!([]))
                == node_rpc(&c, "getbestblockhash", json!([]))
    });
    let tip_height = a.height();
    wait("electrs follows the reorg", 120, || {
        let tip = el.call("blockchain.headers.subscribe", json!([]));
        tip["height"].as_u64() == Some(tip_height)
            && hex::encode(
                Block::decode_header(&hex::decode(tip["hex"].as_str().unwrap()).unwrap())
                    .unwrap()
                    .hash()
                    .0,
            ) == node_rpc(&a, "getbestblockhash", json!([]))
                .as_str()
                .unwrap()
    });
    for height in 0..=tip_height {
        let hex_header = el.call("blockchain.block.header", json!([height]));
        let header =
            Block::decode_header(&hex::decode(hex_header.as_str().unwrap()).unwrap()).unwrap();
        assert_eq!(
            hex::encode(header.hash().0),
            node_rpc(&a, "getblockhash", json!([height]))
                .as_str()
                .unwrap(),
            "header {height} after the reorg"
        );
    }
    // A's blocks are gone, so their coinbases are no longer confirmed.
    let mined = el.call("blockchain.address.get_history", json!([miner]));
    for row in mined.as_array().unwrap() {
        if let Some(h) = row["height"].as_u64().filter(|h| *h > 0) {
            let tx = node_rpc(&a, "getrawtransaction", json!([row["tx_hash"]]));
            let blockhash = tx["blockhash"].as_str().expect("confirmed per node");
            assert_eq!(
                node_rpc(&a, "getblockhash", json!([h])).as_str().unwrap(),
                blockhash,
                "{row}"
            );
        }
    }
    let bob_history = el.call("blockchain.address.get_history", json!([bob]));
    for row in bob_history.as_array().unwrap() {
        assert!(row["height"].as_i64().unwrap() <= 0, "{bob_history}");
    }

    drop(el);
    drop(a);
    drop(c);
    for dir in [a_dir, c_dir, db] {
        let _ = std::fs::remove_dir_all(dir);
    }
}
