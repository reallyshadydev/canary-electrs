//! Read-only `canary.*` methods for a block explorer.
//!
//! They return decoded blocks, transactions and address pages as JSON, so a
//! web front end needs no Canary code and no node credentials of its own.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use canary_consensus::{
    is_coinbase, lottery_odds, split_subsidy, subsidy, Block, Header, NetworkParams, Script, Tx,
    Witness, HALVING_INTERVAL, MAIN_SUPPLY_FEATHERS, TAIL_SUBSIDY,
};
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
/// Addresses per `canary.wallet` / `canary.wallet_history` call.
const MAX_WALLET_ADDRESSES: usize = 200;
const MAX_MEMPOOL_LIST: usize = 100;
const MAX_CHART_BLOCKS: u64 = 2_000;
const MAX_RICH_LIST: usize = 200;
const MAX_MINER_WINDOW: u64 = 100_000;
const TXS_PAGE: usize = 25;
const DAY_MS: u64 = 86_400_000;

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

fn param_addresses(params: &Value, i: usize) -> Result<Vec<String>> {
    let list = param(params, i)
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("expected a list of addresses"))?;
    list.iter()
        .map(|v| {
            v.as_str()
                .map(str::to_string)
                .ok_or_else(|| anyhow!("addresses must be strings"))
        })
        .collect()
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
            "canary.wallet" => self.wallet(&param_addresses(params, 0)?),
            "canary.wallet_history" => self.wallet_history(
                &param_addresses(params, 0)?,
                param_u64(params, 1)?.unwrap_or(0) as usize,
                param_u64(params, 2)?.unwrap_or(25) as usize,
            ),
            "canary.search" => self.search(&param_str(params, 0)?),
            "canary.overview" => self.overview(),
            "canary.chart" => self.chart(
                param(params, 0).and_then(Value::as_str).unwrap_or("days"),
                param_u64(params, 1)?,
            ),
            "canary.miners" => self.miners(param_u64(params, 0)?.unwrap_or(1_000)),
            "canary.richlist" => self.richlist(param_u64(params, 0)?.unwrap_or(100) as usize),
            "canary.txs" => self.recent_txs(param_u64(params, 0)?.unwrap_or(0) as usize),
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
            "miner": self.coinbase_summary(&block)["miner"],
            "fees": self.tracker.index().block_stats(height, height)?.first().map(|(_, s)| s.fees),
            "difficulty": lottery_odds(&header.lottery_target),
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

    fn wallet_address(&self, address: &str) -> Result<String> {
        let lower = address.trim().to_lowercase();
        ensure!(
            lower.starts_with(&format!("{}1", self.hrp)) && lower.len() < 200,
            "{:?} is not a {} address",
            address,
            self.hrp
        );
        Ok(lower)
    }

    /// Light-wallet view of up to `MAX_WALLET_ADDRESSES` addresses: whether each
    /// was ever used, its balance, and its unspent outputs. Outputs a mempool
    /// transaction already spends are left out; mempool outputs have height 0.
    /// `coinbase` and `mature` follow the node wallet's rule (a block reward
    /// spends once tip - height >= coinbase_maturity).
    fn wallet(&self, addresses: &[String]) -> Result<Value> {
        ensure!(
            addresses.len() <= MAX_WALLET_ADDRESSES,
            "at most {} addresses per call",
            MAX_WALLET_ADDRESSES
        );
        let tip = self.tip_height()?;
        let maturity = self.params().coinbase_maturity;
        let mut rows = Vec::new();
        for address in addresses {
            let lower = self.wallet_address(address)?;
            let sh = address_scripthash(&lower);
            let mut status = ScriptHashStatus::new(sh);
            self.tracker.update_scripthash_status(&mut status)?;
            let balance = status.get_balance();
            let mut utxos = Vec::new();
            for u in status.get_unspent() {
                // Only a recent confirmed output can still be an immature reward.
                let mut coinbase = false;
                if u.height > 0 && tip.saturating_sub(u.height) < maturity {
                    if let Some((tx, _, _)) = self.fetch_tx(u.tx_hash)? {
                        coinbase = is_coinbase(&tx);
                    }
                }
                let mature = !coinbase || tip.saturating_sub(u.height) >= maturity;
                utxos.push(json!({
                    "txid": u.tx_hash,
                    "vout": u.tx_pos,
                    "value": u.value,
                    "height": u.height,
                    "coinbase": coinbase,
                    "mature": mature,
                    "matures_at": if coinbase { Some(u.height + maturity) } else { None },
                }));
            }
            rows.push(json!({
                "address": lower,
                "used": !status.get_history().is_empty(),
                "tx_count": status.get_history().len(),
                "confirmed": balance.confirmed,
                "unconfirmed": balance.unconfirmed,
                "utxos": utxos,
            }));
        }
        Ok(json!({
            "height": tip,
            "coinbase_maturity": maturity,
            "relay_fee_per_byte": self.params().relay_fee_feathers_per_byte,
            "addresses": rows,
        }))
    }

    /// One activity list for a set of addresses (a wallet), newest first. Each
    /// row nets what the set received against what it spent, so change back
    /// to the wallet is not counted as a payment.
    fn wallet_history(&self, addresses: &[String], offset: usize, limit: usize) -> Result<Value> {
        ensure!(
            addresses.len() <= MAX_WALLET_ADDRESSES,
            "at most {} addresses per call",
            MAX_WALLET_ADDRESSES
        );
        let mut mine = HashSet::new();
        let mut hashes = HashSet::new();
        let mut entries: HashMap<Txid, i64> = HashMap::new();
        for address in addresses {
            let lower = self.wallet_address(address)?;
            let sh = address_scripthash(&lower);
            let mut status = ScriptHashStatus::new(sh);
            self.tracker.update_scripthash_status(&mut status)?;
            for e in status.get_history() {
                entries.insert(e.tx_hash, e.height);
            }
            hashes.insert(sh);
            mine.insert(lower);
        }
        // mempool first (height 0 / -1), then by height, newest first
        let mut list: Vec<(Txid, i64)> = entries.into_iter().collect();
        list.sort_by_key(|(txid, h)| {
            let key = if *h <= 0 { i64::MAX } else { *h };
            (std::cmp::Reverse(key), *txid)
        });
        let total = list.len();
        let limit = limit.clamp(1, MAX_ADDRESS_PAGE);
        let index = self.tracker.index();
        let mut rows = Vec::new();
        for (txid, height) in list.into_iter().skip(offset).take(limit) {
            let Some((tx, size, _)) = self.fetch_tx(txid)? else {
                continue;
            };
            let coinbase = is_coinbase(&tx);
            let mut received = 0u64;
            let mut out_total = 0u64;
            let mut counterparty = None;
            for out in &tx.outputs {
                out_total += out.value;
                match script_address(self.hrp, &out.script) {
                    Some(a) if mine.contains(&a) => received += out.value,
                    Some(a) if counterparty.is_none() => counterparty = Some(a),
                    _ => {}
                }
            }
            let mut spent = 0u64;
            let mut in_total = 0u64;
            let mut from = None;
            if !coinbase {
                for input in &tx.inputs {
                    let prev_txid: Txid = input.prev.txid.into();
                    let prev = match index.prevout(&prev_txid, input.prev.vout)? {
                        Some(p) => Some((p.scripthash, p.value)),
                        None => self.tracker.mempool().output(&prev_txid, input.prev.vout),
                    };
                    if let Some((sh, value)) = prev {
                        in_total += value;
                        if sh.map(|sh| hashes.contains(&sh)).unwrap_or(false) {
                            spent += value;
                        } else if from.is_none() {
                            from = sh;
                        }
                    }
                }
            }
            let delta = received as i64 - spent as i64;
            let time = if height > 0 {
                Some(self.header_at(height as u64)?.1.time)
            } else {
                None
            };
            let fee = if coinbase || in_total < out_total {
                None
            } else {
                Some(in_total - out_total)
            };
            let kind = if coinbase {
                "mined"
            } else if spent == 0 {
                "received"
            } else if received == out_total {
                "self"
            } else {
                "sent"
            };
            rows.push(json!({
                "txid": txid,
                "height": height,
                "time": time,
                "delta": delta,
                "fee": fee,
                "size": size,
                "kind": kind,
                // where a payment went; a sender is known only by script hash
                "to": if kind == "sent" { counterparty } else { None },
                "from_known": from.is_some(),
            }));
        }
        Ok(json!({ "total": total, "offset": offset, "txs": rows }))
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

impl Explorer<'_> {
    fn params(&self) -> NetworkParams {
        match self.hrp {
            canary_consensus::MAINNET_HRP => NetworkParams::mainnet_draft(),
            canary_consensus::TESTNET_HRP => NetworkParams::testnet(),
            _ => NetworkParams::devnet(),
        }
    }

    /// Stats summed over blocks `from..=to`. Intervals use the parent of `from`.
    fn window(&self, from: u64, to: u64) -> Result<Value> {
        let rows = self.tracker.index().block_stats(from, to)?;
        let first_time = if from > 0 {
            self.header_at(from - 1)?.1.time
        } else {
            self.header_at(0)?.1.time
        };
        let last_time = self.header_at(to)?.1.time;
        let blocks = to + 1 - from;
        let span = last_time.saturating_sub(first_time);
        let counted = if from > 0 {
            blocks
        } else {
            blocks.saturating_sub(1)
        };
        let mut txs = 0u64;
        let mut volume = 0u64;
        let mut fees = 0u64;
        let mut size = 0u64;
        for (_, st) in &rows {
            txs += u64::from(st.txs.saturating_sub(1));
            volume += st.volume;
            fees += st.fees;
            size += u64::from(st.size);
        }
        Ok(json!({
            "from": from,
            "to": to,
            "blocks": blocks,
            "span_ms": span,
            "avg_interval_ms": span.checked_div(counted),
            "txs": txs,
            "volume": volume,
            "fees": fees,
            "bytes": size,
            "complete": rows.len() as u64 == blocks,
        }))
    }

    /// Lowest height whose time is at or after `since`.
    fn height_since(&self, since: u64) -> Result<u64> {
        let tip = self.tip_height()?;
        let mut height = tip;
        while height > 0 && self.header_at(height - 1)?.1.time >= since {
            height -= 1;
        }
        Ok(height)
    }

    fn overview(&self) -> Result<Value> {
        let tip = self.tip_height()?;
        let (hash, header, _) = self.header_at(tip)?;
        let params = self.params();
        let next = tip + 1;
        let era = next / HALVING_INTERVAL;
        let next_halving = (era + 1) * HALVING_INTERVAL;
        let next_subsidy = subsidy(next);
        let (winner, bounty, ladder) = split_subsidy(next_subsidy);
        // Every subsidy so far, genesis included (its output is unspendable).
        let issued: u128 = (0..=tip).map(|h| u128::from(subsidy(h))).sum();
        let index = self.tracker.index();
        let day_from = self.height_since(header.time.saturating_sub(DAY_MS))?;
        let week_from = self.height_since(header.time.saturating_sub(7 * DAY_MS))?;
        let mempool = self.tracker.mempool();
        let mem_bytes: usize = mempool.entries().map(|e| e.size).sum();
        Ok(json!({
            "network": params.name,
            "height": tip,
            "hash": hash,
            "time": header.time,
            "dimension": header.dimension,
            "f_millis": header.f_millis,
            "difficulty": lottery_odds(&header.lottery_target),
            "lottery_target": Hash32::from(header.lottery_target),
            "target_spacing_ms": params.target_spacing_ms,
            "coinbase_maturity": params.coinbase_maturity,
            "max_block_bytes": params.max_block_bytes,
            "relay_fee_per_byte": params.relay_fee_feathers_per_byte,
            "reward": {
                "next_subsidy": next_subsidy,
                "winner": winner,
                "bounty": bounty,
                "ladder": ladder,
                "tail": TAIL_SUBSIDY,
            },
            "halving": {
                "interval": HALVING_INTERVAL,
                "era": era,
                "next_height": next_halving,
                "blocks_left": next_halving - next,
            },
            "supply": {
                "issued": issued.to_string(),
                "main_cap": MAIN_SUPPLY_FEATHERS.to_string(),
                "tail_per_block": TAIL_SUBSIDY,
            },
            "windows": {
                "last_100": self.window(tip.saturating_sub(99), tip)?,
                "last_24h": self.window(day_from.min(tip), tip)?,
                "last_7d": self.window(week_from.min(tip), tip)?,
            },
            "totals": {
                "blocks": tip + 1,
                "txs": index.tx_total()?,
            },
            "mempool": {"count": mempool.txids().len(), "bytes": mem_bytes},
            "explorer_ready": index.explorer_ready()?,
            "alarm": {
                "amber": [params.amber_num, params.amber_den],
                "red": [params.red_num, params.red_den],
                "migration_window": params.migration_window,
                "schemes": canary_primitives::SchemeId::all().iter().map(|scheme| {
                    let dim = params.param_dim[*scheme as u8 as usize];
                    let at = |num: u32, den: u32| (u64::from(dim) * u64::from(num)).div_ceil(u64::from(den.max(1)));
                    json!({
                        "scheme": scheme.to_string(),
                        "param_dimension": dim,
                        "amber_at": at(params.amber_num, params.amber_den),
                        "red_at": at(params.red_num, params.red_den),
                    })
                }).collect::<Vec<_>>(),
            },
        }))
    }

    /// Chart series: per block (`blocks`, the newest `count`) or per UTC day.
    fn chart(&self, kind: &str, count: Option<u64>) -> Result<Value> {
        let tip = self.tip_height()?;
        match kind {
            "blocks" => {
                let count = count.unwrap_or(500).clamp(10, MAX_CHART_BLOCKS);
                let from = tip.saturating_sub(count - 1).max(1);
                let stats: HashMap<u64, _> = self
                    .tracker
                    .index()
                    .block_stats(from, tip)?
                    .into_iter()
                    .collect();
                let mut prev_time = self.header_at(from - 1)?.1.time;
                let mut rows = Vec::new();
                for height in from..=tip {
                    let header = self.header_at(height)?.1;
                    let st = stats.get(&height);
                    rows.push(json!([
                        height,
                        header.time,
                        header.time.saturating_sub(prev_time),
                        odds_f64(&header.lottery_target),
                        header.dimension,
                        st.map(|s| s.txs.saturating_sub(1)),
                        st.map(|s| s.size),
                        st.map(|s| s.fees),
                    ]));
                    prev_time = header.time;
                }
                Ok(json!({
                    "kind": "blocks",
                    "columns": ["height", "time", "interval_ms", "difficulty", "dimension", "txs", "size", "fees"],
                    "rows": rows,
                }))
            }
            "days" => {
                let stats: HashMap<u64, _> = self
                    .tracker
                    .index()
                    .block_stats(0, tip)?
                    .into_iter()
                    .collect();
                // day -> (blocks, txs, volume, fees, bytes, difficulty sum, max dim, first, last time)
                let mut days: Vec<(u64, [f64; 9])> = Vec::new();
                for height in 1..=tip {
                    let header = self.header_at(height)?.1;
                    let day = header.time / DAY_MS * DAY_MS;
                    if days.last().map(|d| d.0) != Some(day) {
                        days.push((
                            day,
                            [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, header.time as f64, 0.0],
                        ));
                    }
                    let d = &mut days.last_mut().expect("pushed").1;
                    d[0] += 1.0;
                    if let Some(st) = stats.get(&height) {
                        d[1] += f64::from(st.txs.saturating_sub(1));
                        d[2] += st.volume as f64;
                        d[3] += st.fees as f64;
                        d[4] += f64::from(st.size);
                    }
                    d[5] += odds_f64(&header.lottery_target);
                    d[6] = d[6].max(f64::from(header.dimension));
                    d[8] = header.time as f64;
                }
                let rows: Vec<Value> = days
                    .iter()
                    .map(|(day, d)| {
                        json!([
                            day,
                            d[0] as u64,
                            d[1] as u64,
                            d[2] as u64,
                            d[3] as u64,
                            d[4] as u64,
                            d[5] / d[0],
                            d[6] as u64,
                        ])
                    })
                    .collect();
                Ok(json!({
                    "kind": "days",
                    "columns": ["day", "blocks", "txs", "volume", "fees", "bytes", "difficulty", "max_dimension"],
                    "rows": rows,
                }))
            }
            other => bail!("unknown chart {:?}: use days or blocks", other),
        }
    }

    /// Payout addresses of the newest `window` blocks (0 = all).
    fn miners(&self, window: u64) -> Result<Value> {
        let tip = self.tip_height()?;
        let window = if window == 0 {
            tip
        } else {
            window.min(MAX_MINER_WINDOW)
        };
        let from = tip.saturating_sub(window.saturating_sub(1)).max(1);
        let index = self.tracker.index();
        let mut by_miner: HashMap<Option<crate::types::ScriptHash>, (u64, u64, u64)> =
            HashMap::new();
        let rows = index.block_stats(from, tip)?;
        for (height, st) in &rows {
            let e = by_miner.entry(st.miner).or_insert((0, 0, 0));
            e.0 += 1;
            e.1 += st.reward;
            e.2 = e.2.max(*height);
        }
        let total = rows.len() as u64;
        let mut list: Vec<_> = by_miner.into_iter().collect();
        list.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(b.1 .2.cmp(&a.1 .2)));
        let mut out = Vec::new();
        for (sh, (blocks, reward, last)) in list.into_iter().take(50) {
            let address = match sh {
                Some(sh) => index.address_of(&sh)?,
                None => None,
            };
            out.push(json!({
                "address": address,
                "blocks": blocks,
                "share": if total > 0 { blocks as f64 / total as f64 } else { 0.0 },
                "reward": reward,
                "last_height": last,
            }));
        }
        Ok(json!({"from": from, "to": tip, "blocks": total, "miners": out}))
    }

    fn richlist(&self, limit: usize) -> Result<Value> {
        let limit = limit.clamp(1, MAX_RICH_LIST);
        let index = self.tracker.index();
        let balances = index.balances()?;
        let holders = balances.len();
        let total: u64 = balances.values().map(|(v, _)| *v).sum();
        let mut list: Vec<_> = balances.into_iter().collect();
        list.sort_by(|a, b| b.1 .0.cmp(&a.1 .0).then(a.0 .0.cmp(&b.0 .0)));
        let mut rows = Vec::new();
        for (sh, (balance, outputs)) in list.into_iter().take(limit) {
            rows.push(json!({
                "address": index.address_of(&sh)?,
                "balance": balance,
                "outputs": outputs,
                "share": if total > 0 { balance as f64 / total as f64 } else { 0.0 },
            }));
        }
        Ok(json!({
            "height": self.tip_height()?,
            "holders": holders,
            "total": total,
            "rows": rows,
        }))
    }

    fn recent_txs(&self, offset: usize) -> Result<Value> {
        let index = self.tracker.index();
        let total = index.tx_total()?;
        let mut rows = Vec::new();
        for r in index.recent_txs(offset.min(100_000), TXS_PAGE)? {
            let Some((tx, size, _)) = self.fetch_tx(r.txid)? else {
                continue;
            };
            let out_total: u64 = tx.outputs.iter().map(|o| o.value).sum();
            let mut in_total = Some(0u64);
            for input in &tx.inputs {
                match index.prevout(&input.prev.txid.into(), input.prev.vout)? {
                    Some(p) => in_total = in_total.map(|t| t + p.value),
                    None => in_total = None,
                }
            }
            let to = tx
                .outputs
                .iter()
                .find_map(|o| script_address(self.hrp, &o.script));
            rows.push(json!({
                "txid": r.txid,
                "height": r.height,
                "time": self.header_at(u64::from(r.height))?.1.time,
                "inputs": tx.inputs.len(),
                "outputs": tx.outputs.len(),
                "total_out": out_total,
                "fee": in_total.and_then(|i| i.checked_sub(out_total)),
                "size": size,
                "to": to,
            }));
        }
        Ok(json!({"total": total, "offset": offset, "txs": rows}))
    }
}

/// Expected lottery tickets per block, `2^256 / target`, as a float for charts.
fn odds_f64(target: &canary_primitives::Hash) -> f64 {
    let t = target
        .0
        .iter()
        .fold(0f64, |acc, b| acc * 256.0 + f64::from(*b));
    if t == 0.0 {
        0.0
    } else {
        2f64.powi(256) / t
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
