//! Read-only `canary.*` methods for a block explorer.
//!
//! They return decoded blocks, transactions and address pages as JSON, so a
//! web front end needs no Canary code and no node credentials of its own.

use std::collections::HashMap;

use anyhow::{Context, Result};
use canary_consensus::{is_coinbase, Block, Header, Script, Tx, Witness};
use serde_json::{json, Value};

use crate::{
    daemon::Daemon,
    status::ScriptHashStatus,
    tracker::Tracker,
    types::{address_scripthash, script_address, BlockHash, Hash32, Txid},
};

const MAX_BLOCKS_PAGE: u64 = 25;
const MAX_BLOCK_TXS: usize = 500;
const MAX_ADDRESS_PAGE: usize = 50;
const MAX_MEMPOOL_LIST: usize = 100;

pub(crate) struct Explorer<'a> {
    pub tracker: &'a Tracker,
    pub daemon: &'a Daemon,
    pub hrp: &'static str,
}

fn param(params: &Value, i: usize) -> Option<&Value> {
    params
        .as_array()
        .and_then(|a| a.get(i))
        .filter(|v| !v.is_null())
}

fn param_u64(params: &Value, i: usize) -> Result<Option<u64>> {
    match param(params, i) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| anyhow!("parameter {} must be a whole number", i)),
    }
}

fn param_str(params: &Value, i: usize) -> Result<String> {
    param(params, i)
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .ok_or_else(|| anyhow!("parameter {} must be text", i))
}

impl Explorer<'_> {
    pub fn handle(&self, method: &str, params: &Value) -> Result<Value> {
        match method {
            "canary.tip" => self.tip(),
            "canary.blocks" => self.blocks(param_u64(params, 0)?, param_u64(params, 1)?),
            "canary.block" => self.block(self.block_ref(param(params, 0))?),
            "canary.tx" => self.tx(param_str(params, 0)?.parse()?),
            "canary.address" => self.address(
                &param_str(params, 0)?,
                param_u64(params, 1)?.unwrap_or(0) as usize,
                param_u64(params, 2)?.unwrap_or(25) as usize,
            ),
            "canary.mempool" => self.mempool(),
            "canary.search" => self.search(&param_str(params, 0)?),
            _ => bail!("unknown method {}", method),
        }
    }

    fn tip_height(&self) -> Result<u64> {
        self.tracker
            .tip()
            .map(|(h, _)| h)
            .ok_or_else(|| anyhow!("no blocks indexed yet"))
    }

    fn header_at(&self, height: u64) -> Result<(BlockHash, Header, usize)> {
        let entry = self
            .tracker
            .headers()
            .get(height as usize)
            .ok_or_else(|| anyhow!("no block at height {}", height))?;
        let header = Block::decode_header(&entry.bytes)
            .map_err(|e| anyhow!("header {} does not decode: {:?}", height, e))?;
        Ok((entry.hash, header, entry.bytes.len()))
    }

    /// A height (number or digits) or a block hash.
    fn block_ref(&self, value: Option<&Value>) -> Result<u64> {
        let value = value.ok_or_else(|| anyhow!("give a block height or hash"))?;
        if let Some(h) = value.as_u64() {
            return Ok(h);
        }
        let text = value.as_str().unwrap_or("").trim();
        if !text.is_empty() && text.len() < 16 && text.bytes().all(|b| b.is_ascii_digit()) {
            return Ok(text.parse()?);
        }
        let hash: BlockHash = text.parse()?;
        self.tracker
            .height_of(&hash)
            .ok_or_else(|| anyhow!("block {} is not in the best chain", hash))
    }

    fn tip(&self) -> Result<Value> {
        let height = self.tip_height()?;
        let (hash, header, _) = self.header_at(height)?;
        Ok(json!({
            "height": height,
            "hash": hash,
            "time": header.time,
            "dimension": header.dimension,
            "mempool_count": self.tracker.mempool().txids().len(),
            "network_hrp": self.hrp,
        }))
    }

    fn coinbase_summary(&self, block: &Block) -> Value {
        let Some(coinbase) = block.txs.first() else {
            return Value::Null;
        };
        let to = coinbase
            .outputs
            .iter()
            .find_map(|o| script_address(self.hrp, &o.script));
        let reward: u64 = coinbase.outputs.iter().map(|o| o.value).sum();
        json!({"miner": to, "reward": reward})
    }

    fn blocks(&self, start: Option<u64>, count: Option<u64>) -> Result<Value> {
        let tip = self.tip_height()?;
        let start = start.unwrap_or(tip).min(tip);
        let count = count.unwrap_or(15).clamp(1, MAX_BLOCKS_PAGE);
        let mut rows = Vec::new();
        for height in (start.saturating_sub(count - 1)..=start).rev() {
            let (hash, header, _) = self.header_at(height)?;
            let block = self.daemon.block(hash)?;
            let coinbase = self.coinbase_summary(&block);
            rows.push(json!({
                "height": height,
                "hash": hash,
                "time": header.time,
                "tx_count": header.tx_count,
                "size": block.encode().len(),
                "dimension": header.dimension,
                "miner": coinbase["miner"],
                "reward": coinbase["reward"],
            }));
        }
        Ok(json!({"tip": tip, "blocks": rows}))
    }

    fn block(&self, height: u64) -> Result<Value> {
        let tip = self.tip_height()?;
        let (hash, header, header_size) = self.header_at(height)?;
        let block = self.daemon.block(hash)?;
        let next = self
            .tracker
            .headers()
            .get(height as usize + 1)
            .map(|h| h.hash);
        let txs: Vec<Value> = block
            .txs
            .iter()
            .take(MAX_BLOCK_TXS)
            .map(|tx| self.tx_summary(tx))
            .collect();
        Ok(json!({
            "hash": hash,
            "height": height,
            "confirmations": tip - height + 1,
            "previous": if height > 0 { Some(Hash32::from(header.prev)) } else { None },
            "next": next,
            "time": header.time,
            "version": header.version,
            "merkle": Hash32::from(header.merkle),
            "witness_root": Hash32::from(header.witness_root),
            "utxo_root": Hash32::from(header.utxo_root),
            "lottery_target": Hash32::from(header.lottery_target),
            "dimension": header.dimension,
            "f_millis": header.f_millis,
            "nonce": header.nonce.to_string(),
            "vector_len": header.vector.len(),
            "header_size": header_size,
            "size": block.encode().len(),
            "tx_count": header.tx_count,
            "txs": txs,
            "txs_shown": txs.len(),
            "reward": self.coinbase_summary(&block)["reward"],
        }))
    }

    fn tx_summary(&self, tx: &Tx) -> Value {
        let outputs: Vec<Value> = tx
            .outputs
            .iter()
            .take(10)
            .map(|o| json!({"value": o.value, "address": script_address(self.hrp, &o.script), "kind": script_kind(&o.script)}))
            .collect();
        json!({
            "txid": Hash32::from(tx.txid()),
            "coinbase": is_coinbase(tx),
            "inputs": tx.inputs.len(),
            "outputs": outputs,
            "output_count": tx.outputs.len(),
            "total_out": tx.outputs.iter().map(|o| o.value).sum::<u64>(),
        })
    }

    fn fetch_tx(&self, txid: Txid) -> Result<Option<(Tx, usize, Option<BlockHash>)>> {
        Ok(match self.daemon.raw_transaction(txid)? {
            None => None,
            Some(raw) => Some((
                Tx::decode(&raw.bytes)
                    .map_err(|e| anyhow!("tx {} does not decode: {:?}", txid, e))?,
                raw.bytes.len(),
                raw.blockhash,
            )),
        })
    }

    fn tx(&self, txid: Txid) -> Result<Value> {
        let (tx, size, blockhash) = self
            .fetch_tx(txid)?
            .ok_or_else(|| anyhow!("transaction {} not found", txid))?;
        let index = self.tracker.index();
        let mempool = self.tracker.mempool();
        let height = blockhash.and_then(|h| self.tracker.height_of(&h));
        let tip = self.tip_height()?;
        let time = match height {
            Some(h) => Some(self.header_at(h)?.1.time),
            None => None,
        };
        let coinbase = is_coinbase(&tx);

        let mut prev_cache: HashMap<Txid, Tx> = HashMap::new();
        let mut inputs = Vec::new();
        let mut input_total = Some(0u64);
        if !coinbase {
            for input in &tx.inputs {
                let prev_txid: Txid = input.prev.txid.into();
                if let std::collections::hash_map::Entry::Vacant(e) = prev_cache.entry(prev_txid) {
                    if let Some((prev, _, _)) = self.fetch_tx(prev_txid)? {
                        e.insert(prev);
                    }
                }
                let prev_out = prev_cache
                    .get(&prev_txid)
                    .and_then(|p| p.outputs.get(input.prev.vout as usize));
                match prev_out {
                    Some(out) => input_total = input_total.map(|t| t + out.value),
                    None => input_total = None,
                }
                inputs.push(json!({
                    "txid": prev_txid,
                    "vout": input.prev.vout,
                    "value": prev_out.map(|o| o.value),
                    "address": prev_out.and_then(|o| script_address(self.hrp, &o.script)),
                    "witness": witness_kind(&input.witness),
                }));
            }
        }
        let mut outputs = Vec::new();
        for (n, out) in tx.outputs.iter().enumerate() {
            let n = n as u32;
            let spent = match index.spent_by(&txid, n)? {
                Some((by, h)) => json!({"txid": by, "height": h}),
                None => match mempool.spender(&txid, n) {
                    Some(by) => json!({"txid": by, "height": 0}),
                    None => Value::Null,
                },
            };
            outputs.push(json!({
                "n": n,
                "value": out.value,
                "address": script_address(self.hrp, &out.script),
                "script": script_view(&out.script),
                "spent": spent,
            }));
        }
        let output_total: u64 = tx.outputs.iter().map(|o| o.value).sum();
        let fee = if coinbase {
            None
        } else {
            input_total.and_then(|i| i.checked_sub(output_total))
        };
        Ok(json!({
            "txid": txid,
            "coinbase": coinbase,
            "version": tx.version,
            "lock_time": tx.lock_time,
            "size": size,
            "blockhash": blockhash,
            "height": height,
            "confirmations": height.map(|h| tip.saturating_sub(h) + 1).unwrap_or(0),
            "time": time,
            "mempool": blockhash.is_none(),
            "inputs": inputs,
            "outputs": outputs,
            "total_in": input_total,
            "total_out": output_total,
            "fee": fee,
        }))
    }

    fn address(&self, address: &str, offset: usize, limit: usize) -> Result<Value> {
        let lower = address.to_lowercase();
        ensure!(
            lower.starts_with(&format!("{}1", self.hrp)),
            "{:?} is not a {} address",
            address,
            self.hrp
        );
        let sh = address_scripthash(&lower);
        let mut status = ScriptHashStatus::new(sh);
        self.tracker.update_scripthash_status(&mut status)?;
        let balance = status.get_balance();
        let history = status.get_history();
        let utxo_count = status.get_unspent().len();
        let received: u64 = self
            .tracker
            .index()
            .funding(&sh)?
            .iter()
            .map(|f| f.value)
            .sum();

        // Newest first: mempool entries are at the end of the Electrum order.
        let limit = limit.clamp(1, MAX_ADDRESS_PAGE);
        let index = self.tracker.index();
        let mut rows = Vec::new();
        for entry in history.iter().rev().skip(offset).take(limit) {
            let mut delta: i64 = 0;
            let mut time = None;
            if let Some((tx, _, _)) = self.fetch_tx(entry.tx_hash)? {
                for out in &tx.outputs {
                    if script_address(self.hrp, &out.script).as_deref() == Some(lower.as_str()) {
                        delta += out.value as i64;
                    }
                }
                if !is_coinbase(&tx) {
                    for input in &tx.inputs {
                        let prev_txid: Txid = input.prev.txid.into();
                        let prev = match index.prevout(&prev_txid, input.prev.vout)? {
                            Some(p) => Some((p.scripthash, p.value)),
                            None => self.tracker.mempool().output(&prev_txid, input.prev.vout),
                        };
                        if let Some((Some(prev_sh), value)) = prev {
                            if prev_sh == sh {
                                delta -= value as i64;
                            }
                        }
                    }
                }
            }
            if entry.height > 0 {
                time = Some(self.header_at(entry.height as u64)?.1.time);
            }
            rows.push(json!({
                "txid": entry.tx_hash,
                "height": entry.height,
                "time": time,
                "delta": delta,
            }));
        }
        Ok(json!({
            "address": lower,
            "scripthash": sh,
            "balance": balance.confirmed,
            "unconfirmed": balance.unconfirmed,
            "received": received,
            "tx_count": history.len(),
            "utxo_count": utxo_count,
            "offset": offset,
            "txs": rows,
        }))
    }

    fn mempool(&self) -> Result<Value> {
        let mempool = self.tracker.mempool();
        let mut entries: Vec<_> = mempool.entries().collect();
        entries
            .sort_by_key(|e| std::cmp::Reverse(e.fee.unwrap_or(0) * 1000 / e.size.max(1) as u64));
        let rows: Vec<Value> = entries
            .iter()
            .take(MAX_MEMPOOL_LIST)
            .map(|e| {
                json!({
                    "txid": e.txid,
                    "size": e.size,
                    "fee": e.fee,
                    "total_out": e.tx.outputs.iter().map(|o| o.value).sum::<u64>(),
                })
            })
            .collect();
        Ok(json!({
            "count": entries.len(),
            "bytes": entries.iter().map(|e| e.size).sum::<usize>(),
            "txs": rows,
        }))
    }

    /// What a search box string points at.
    fn search(&self, query: &str) -> Result<Value> {
        let q = query.trim();
        ensure!(
            !q.is_empty(),
            "type a height, block hash, transaction id or address"
        );
        if q.len() < 16 && q.bytes().all(|b| b.is_ascii_digit()) {
            let height: u64 = q.parse()?;
            ensure!(
                height <= self.tip_height()?,
                "no block at height {}",
                height
            );
            return Ok(json!({"type": "block", "height": height}));
        }
        let lower = q.to_lowercase();
        if lower.starts_with(&format!("{}1", self.hrp)) {
            return Ok(json!({"type": "address", "address": lower}));
        }
        let hash: Hash32 = lower
            .parse()
            .context("not a height, 64-character hash or address")?;
        if let Some(height) = self.tracker.height_of(&hash) {
            return Ok(json!({"type": "block", "height": height}));
        }
        if self.daemon.raw_transaction(hash)?.is_some() {
            return Ok(json!({"type": "tx", "txid": hash}));
        }
        bail!("nothing found for {}", q)
    }
}

fn script_kind(script: &Script) -> &'static str {
    match script {
        Script::PayToKey { .. } => "pay-to-key",
        Script::Vault { .. } => "vault",
        Script::Treasury { .. } => "treasury",
        Script::Null => "null",
        Script::Note(_) => "note",
        Script::Honeypot { .. } => "honeypot",
    }
}

fn script_view(script: &Script) -> Value {
    let mut view = json!({"kind": script_kind(script)});
    match script {
        Script::PayToKey { scheme, .. } => view["scheme"] = json!(scheme.to_string()),
        Script::Treasury { kind } => view["treasury"] = json!(format!("{:?}", kind).to_lowercase()),
        Script::Honeypot { scheme } => view["scheme"] = json!(scheme.to_string()),
        Script::Note(bytes) => {
            view["hex"] = json!(hex::encode(bytes));
            let text = String::from_utf8_lossy(bytes);
            if text.chars().all(|c| !c.is_control()) {
                view["text"] = json!(text);
            }
        }
        Script::Vault { .. } | Script::Null => {}
    }
    view
}

fn witness_kind(witness: &Witness) -> Value {
    match witness {
        Witness::Empty => json!({"kind": "empty"}),
        Witness::Standard { scheme, .. } => {
            json!({"kind": "standard", "scheme": scheme.to_string()})
        }
        Witness::Emergency { .. } => json!({"kind": "emergency"}),
    }
}
