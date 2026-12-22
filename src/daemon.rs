//! JSON-RPC client for a local Canary node.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use canary_consensus::{Block, Tx};
use serde_json::{json, Value};

use crate::{
    config::Config,
    signals::ExitFlag,
    types::{Auth, BlockHash, Hash32, Txid},
};

/// An error the node returned for a call (as opposed to a transport failure).
#[derive(Debug, Clone)]
pub struct NodeError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for NodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "node error {}: {}", self.code, self.message)
    }
}

impl std::error::Error for NodeError {}

/// Chain facts from `getblockchaininfo`.
pub struct ChainInfo {
    pub network: String,
    pub blocks: u64,
    pub genesis: BlockHash,
}

/// A mempool or confirmed transaction from `getrawtransaction`.
pub struct RawTx {
    pub bytes: Vec<u8>,
    pub blockhash: Option<BlockHash>,
}

pub struct Daemon {
    addr: SocketAddr,
    auth: Auth,
    timeout: Duration,
}

impl Daemon {
    pub fn connect(config: &Config, exit_flag: &ExitFlag) -> Result<Self> {
        let daemon = Self {
            addr: config.daemon_rpc_addr,
            auth: config.daemon_auth.get_auth(),
            timeout: config.jsonrpc_timeout,
        };
        loop {
            exit_flag.poll()?;
            match daemon.chain_info() {
                Ok(info) => {
                    ensure!(
                        info.network == config.network.name(),
                        "the node at {} is on {}, not {}",
                        daemon.addr,
                        info.network,
                        config.network.name()
                    );
                    info!(
                        "connected to the Canary node at {}: {} height {}",
                        daemon.addr, info.network, info.blocks
                    );
                    return Ok(daemon);
                }
                Err(err) => {
                    warn!("waiting for the Canary node at {}: {:#}", daemon.addr, err);
                    std::thread::sleep(Duration::from_secs(3));
                }
            }
        }
    }

    fn credentials(&self) -> Result<(String, String)> {
        match &self.auth {
            Auth::UserPass(user, pass) => Ok((user.clone(), pass.clone())),
            Auth::CookieFile(path) => {
                let bytes = std::fs::read(path)
                    .with_context(|| format!("failed to read cookie file {}", path.display()))?;
                let text = String::from_utf8_lossy(&bytes);
                let line = text
                    .trim_start_matches('\u{feff}')
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let (user, pass) = line
                    .split_once(':')
                    .ok_or_else(|| anyhow!("cookie file {} has no ':'", path.display()))?;
                Ok((user.to_string(), pass.trim().to_string()))
            }
        }
    }

    /// One JSON-RPC call. The node closes the connection after each reply.
    pub fn call(&self, method: &str, params: Value) -> Result<Value> {
        let (user, pass) = self.credentials()?;
        let body =
            json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).to_string();
        let mut stream = TcpStream::connect_timeout(&self.addr, self.timeout)
            .with_context(|| format!("failed to connect to the node at {}", self.addr))?;
        stream.set_read_timeout(Some(self.timeout))?;
        stream.set_write_timeout(Some(self.timeout))?;
        let auth = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"));
        let request = format!(
            "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nAuthorization: Basic {auth}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(request.as_bytes())?;
        let mut reply = Vec::new();
        stream
            .read_to_end(&mut reply)
            .with_context(|| format!("{} failed to read the reply", method))?;
        let head_end = reply
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or_else(|| anyhow!("{}: reply has no HTTP head", method))?;
        let head = String::from_utf8_lossy(&reply[..head_end]);
        let status_line = head.lines().next().unwrap_or("");
        if status_line.contains(" 401") || status_line.contains(" 403") {
            bail!("the node refused the RPC credentials ({})", status_line);
        }
        let value: Value = serde_json::from_slice(&reply[head_end + 4..])
            .with_context(|| format!("{}: reply is not JSON ({})", method, status_line))?;
        if let Some(error) = value.get("error").filter(|e| !e.is_null()) {
            let err = NodeError {
                code: error.get("code").and_then(Value::as_i64).unwrap_or(-1),
                message: error
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| error.to_string()),
            };
            return Err(anyhow::Error::new(err).context(format!("{} failed", method)));
        }
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    }

    pub fn chain_info(&self) -> Result<ChainInfo> {
        let v = self.call("getblockchaininfo", json!([]))?;
        let text = |key: &str| -> Result<String> {
            v.get(key)
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| anyhow!("getblockchaininfo: no {}", key))
        };
        Ok(ChainInfo {
            network: text("network")?,
            blocks: v
                .get("blocks")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow!("getblockchaininfo: no blocks"))?,
            genesis: text("genesis")?.parse()?,
        })
    }

    pub fn block_hash(&self, height: u64) -> Result<BlockHash> {
        let v = self.call("getblockhash", json!([height]))?;
        v.as_str()
            .ok_or_else(|| anyhow!("getblockhash {}: not a string", height))?
            .parse()
    }

    /// The whole block. Needs a node with `getblock <hash> 0`.
    pub fn block(&self, hash: BlockHash) -> Result<Block> {
        let v = self.call("getblock", json!([hash.to_hex(), 0]))?;
        let text = v.as_str().ok_or_else(|| {
            anyhow!("getblock {} 0 did not return hex: the node needs the raw getblock RPC (Canary-Coin PR #29)", hash)
        })?;
        let bytes = hex::decode(text)?;
        let block = Block::decode(&bytes)
            .map_err(|e| anyhow!("block {} does not decode: {:?}", hash, e))?;
        ensure!(
            Hash32::from(block.hash()) == hash,
            "getblock {} returned block {}",
            hash,
            Hash32::from(block.hash())
        );
        Ok(block)
    }

    pub fn block_txids(&self, hash: BlockHash) -> Result<Vec<Txid>> {
        let v = self.call("getblock", json!([hash.to_hex()]))?;
        v.get("tx")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("getblock {}: no tx list", hash))?
            .iter()
            .map(|t| {
                t.as_str()
                    .ok_or_else(|| anyhow!("getblock: bad txid"))?
                    .parse()
            })
            .collect()
    }

    pub fn mempool_txids(&self) -> Result<Vec<Txid>> {
        let v = self.call("getrawmempool", json!([]))?;
        v.as_array()
            .ok_or_else(|| anyhow!("getrawmempool: not a list"))?
            .iter()
            .map(|t| {
                t.as_str()
                    .ok_or_else(|| anyhow!("getrawmempool: bad txid"))?
                    .parse()
            })
            .collect()
    }

    /// `None` when the node does not know the transaction.
    pub fn raw_transaction(&self, txid: Txid) -> Result<Option<RawTx>> {
        let v = match self.call("getrawtransaction", json!([txid.to_hex()])) {
            Ok(v) => v,
            Err(err) if is_node_error(&err) => return Ok(None),
            Err(err) => return Err(err),
        };
        let bytes = hex::decode(
            v.get("hex")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("getrawtransaction {}: no hex", txid))?,
        )?;
        let blockhash = match v.get("blockhash").and_then(Value::as_str) {
            Some(text) => Some(text.parse()?),
            None => None,
        };
        Ok(Some(RawTx { bytes, blockhash }))
    }

    pub fn broadcast(&self, tx_hex: &str) -> Result<Txid> {
        let bytes = hex::decode(tx_hex.trim()).context("transaction is not hex")?;
        Tx::decode(&bytes).map_err(|e| anyhow!("transaction does not decode: {:?}", e))?;
        let v = self.call("sendrawtransaction", json!([hex::encode(bytes)]))?;
        v.as_str()
            .ok_or_else(|| anyhow!("sendrawtransaction: no txid"))?
            .parse()
    }

    /// Relay fee in feathers per byte, from `getmempoolinfo`.
    pub fn relay_fee_per_byte(&self) -> Result<u64> {
        let v = self.call("getmempoolinfo", json!([]))?;
        let text = match v.get("fee_rate") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => bail!("getmempoolinfo: no fee_rate"),
        };
        let digits: String = text.chars().filter(char::is_ascii_digit).collect();
        digits
            .parse()
            .with_context(|| format!("getmempoolinfo: fee_rate {:?}", text))
    }
}

/// True when the error came from the node itself (unknown tx, rejected tx...).
pub fn is_node_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<NodeError>().is_some())
}

pub fn node_error(err: &anyhow::Error) -> Option<&NodeError> {
    err.chain()
        .find_map(|cause| cause.downcast_ref::<NodeError>())
}
