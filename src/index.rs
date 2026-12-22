//! Address index of the Canary chain, stored in redb.
//!
//! Tables (all keys big-endian so they sort by height and position):
//! - `headers`:  height -> block hash (32) ++ encoded header
//! - `funding`:  scripthash ++ height ++ tx position ++ vout -> txid ++ value
//! - `spending`: scripthash ++ height ++ tx position -> txid
//! - `txout`:    txid ++ vout -> scripthash (zero if no address) ++ value ++ height
//! - `spent`:    txid ++ vout -> spending txid ++ height
//! - `undo`:     height -> every key that block added, to roll it back on a reorg
//! - `blockstats`: height -> size, counts, reward, fees, volume and payout (explorer)
//! - `txs`:      height ++ tx position -> txid, for non-coinbase transactions (explorer)
//! - `addresses`: scripthash -> address text, to show rich-list rows (explorer)
//!
//! Indexes made before the explorer tables are filled in once by a backfill
//! that runs a batch at a time after the index reaches the tip.

use std::path::Path;

use anyhow::{Context, Result};
use canary_consensus::{is_coinbase, Block};
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};

use crate::{
    daemon::Daemon,
    signals::ExitFlag,
    types::{output_scripthash, BlockHash, Hash32, ScriptHash, Txid},
};

const HEADERS: TableDefinition<u64, &[u8]> = TableDefinition::new("headers");
const FUNDING: TableDefinition<&[u8], &[u8]> = TableDefinition::new("funding");
const SPENDING: TableDefinition<&[u8], &[u8]> = TableDefinition::new("spending");
const TXOUT: TableDefinition<&[u8], &[u8]> = TableDefinition::new("txout");
const SPENT: TableDefinition<&[u8], &[u8]> = TableDefinition::new("spent");
const UNDO: TableDefinition<u64, &[u8]> = TableDefinition::new("undo");
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const BLOCKSTATS: TableDefinition<u64, &[u8]> = TableDefinition::new("blockstats");
const TXS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("txs");
const ADDRESSES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("addresses");

/// Next height the explorer backfill fills, and the height it stops at.
const META_BACKFILL_NEXT: &str = "explorer_backfill_next";
const META_BACKFILL_END: &str = "explorer_backfill_end";

const T_FUNDING: u8 = 1;
const T_SPENDING: u8 = 2;
const T_TXOUT: u8 = 3;
const T_SPENT: u8 = 4;
const T_TXS: u8 = 5;

/// Blocks indexed per sync call (and per database commit). Each call returns
/// after one batch, so the server answers requests during a long catch-up.
const BATCH: usize = 50;

pub struct HeaderEntry {
    pub hash: BlockHash,
    pub bytes: Vec<u8>,
}

/// An output paying a script hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Funding {
    pub height: u32,
    pub pos: u32,
    pub txid: Txid,
    pub vout: u32,
    pub value: u64,
}

/// Per-block figures for the explorer. `reward` is the coinbase total
/// (subsidy plus fees), `volume` what non-coinbase transactions paid out, and
/// `miner` the first coinbase output that has an address.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockStats {
    pub size: u32,
    pub txs: u32,
    pub inputs: u32,
    pub outputs: u32,
    pub reward: u64,
    pub fees: u64,
    pub volume: u64,
    pub miner: Option<ScriptHash>,
}

impl BlockStats {
    const LEN: usize = 4 * 4 + 8 * 3 + 32;

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::LEN);
        for v in [self.size, self.txs, self.inputs, self.outputs] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        for v in [self.reward, self.fees, self.volume] {
            out.extend_from_slice(&v.to_be_bytes());
        }
        out.extend_from_slice(&self.miner.unwrap_or_default().0);
        out
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != Self::LEN {
            return None;
        }
        let u64_at = |i: usize| u64::from_be_bytes(bytes[i..i + 8].try_into().expect("8 bytes"));
        let miner = Hash32::from_slice(&bytes[40..72]).expect("32 bytes");
        Some(Self {
            size: be32(&bytes[0..4]),
            txs: be32(&bytes[4..8]),
            inputs: be32(&bytes[8..12]),
            outputs: be32(&bytes[12..16]),
            reward: u64_at(16),
            fees: u64_at(24),
            volume: u64_at(32),
            miner: (miner != Hash32::default()).then_some(miner),
        })
    }
}

/// A confirmed non-coinbase transaction, newest first in [`Index::recent_txs`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TxRef {
    pub height: u32,
    pub pos: u32,
    pub txid: Txid,
}

/// A previous output, as the index knows it.
#[derive(Clone, Copy, Debug)]
pub struct PrevOut {
    pub scripthash: Option<ScriptHash>,
    pub value: u64,
}

pub struct Index {
    db: Database,
    hrp: &'static str,
    headers: Vec<HeaderEntry>,
    /// Bumped on every change, so callers can tell when to recompute.
    generation: u64,
}

pub fn outpoint_key(txid: &Txid, vout: u32) -> [u8; 36] {
    let mut key = [0u8; 36];
    key[..32].copy_from_slice(&txid.0);
    key[32..].copy_from_slice(&vout.to_be_bytes());
    key
}

fn push_undo(undo: &mut Vec<u8>, table: u8, key: &[u8]) {
    undo.push(table);
    undo.extend_from_slice(&(key.len() as u16).to_be_bytes());
    undo.extend_from_slice(key);
}

impl Index {
    pub fn open(dir: &Path, hrp: &'static str, genesis: BlockHash) -> Result<Self> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        let path = dir.join("index.redb");
        let db = Database::create(&path)
            .with_context(|| format!("failed to open {}", path.display()))?;
        let txn = db.begin_write()?;
        {
            txn.open_table(HEADERS)?;
            txn.open_table(FUNDING)?;
            txn.open_table(SPENDING)?;
            txn.open_table(TXOUT)?;
            txn.open_table(SPENT)?;
            txn.open_table(UNDO)?;
            txn.open_table(BLOCKSTATS)?;
            txn.open_table(TXS)?;
            txn.open_table(ADDRESSES)?;
            let mut meta = txn.open_table(META)?;
            let stored = meta.get("genesis")?.map(|v| v.value().to_vec());
            match stored {
                Some(bytes) => ensure!(
                    bytes == genesis.0,
                    "{} indexes another chain (genesis {}), not {}: use another db_dir",
                    path.display(),
                    hex::encode(&bytes),
                    genesis
                ),
                None => {
                    meta.insert("genesis", genesis.0.as_slice())?;
                    meta.insert("hrp", hrp.as_bytes())?;
                }
            }
        }
        txn.commit()?;

        let mut headers = Vec::new();
        {
            let txn = db.begin_read()?;
            let table = txn.open_table(HEADERS)?;
            for row in table.iter()? {
                let (height, value) = row?;
                ensure!(
                    height.value() == headers.len() as u64,
                    "header table has a gap at {}",
                    headers.len()
                );
                let value = value.value();
                headers.push(HeaderEntry {
                    hash: Hash32::from_slice(&value[..32]).expect("32 bytes"),
                    bytes: value[32..].to_vec(),
                });
            }
        }
        info!("index at {} has {} blocks", path.display(), headers.len());
        {
            // An index from before the explorer tables: fill them in later.
            let txn = db.begin_write()?;
            {
                let mut meta = txn.open_table(META)?;
                let started = meta.get(META_BACKFILL_END)?.is_some();
                if !started {
                    let stats_rows = txn.open_table(BLOCKSTATS)?.len()?;
                    let end = if stats_rows == 0 {
                        headers.len() as u64
                    } else {
                        0
                    };
                    meta.insert(META_BACKFILL_NEXT, 0u64.to_be_bytes().as_slice())?;
                    meta.insert(META_BACKFILL_END, end.to_be_bytes().as_slice())?;
                    if end > 0 {
                        info!("explorer tables will be filled for blocks 0..{}", end);
                    }
                }
            }
            txn.commit()?;
        }
        Ok(Self {
            db,
            hrp,
            headers,
            generation: 0,
        })
    }

    pub fn hrp(&self) -> &'static str {
        self.hrp
    }

    pub fn headers(&self) -> &[HeaderEntry] {
        &self.headers
    }

    pub fn tip_height(&self) -> Option<u64> {
        self.headers.len().checked_sub(1).map(|h| h as u64)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Indexes up to one batch of new blocks, after rolling back any the node
    /// dropped. Returns true when nothing was left to do.
    pub fn sync(&mut self, daemon: &Daemon, exit_flag: &ExitFlag) -> Result<bool> {
        let info = daemon.chain_info()?;
        let mut changed = false;

        // Roll back blocks the node no longer has on its best chain.
        while let Some(tip) = self.tip_height() {
            let ours = self.headers[tip as usize].hash;
            if tip <= info.blocks && daemon.block_hash(tip)? == ours {
                break;
            }
            ensure!(tip > 0, "the node's genesis block differs from the index");
            self.rollback(tip)?;
            changed = true;
        }

        let next = self.headers.len() as u64;
        if next <= info.blocks {
            exit_flag.poll()?;
            let end = std::cmp::min(info.blocks, next + BATCH as u64 - 1);
            let txn = self.db.begin_write()?;
            let mut added: Vec<HeaderEntry> = Vec::new();
            let mut reorged = false;
            for height in next..=end {
                let hash = daemon.block_hash(height)?;
                let block = daemon.block(hash)?;
                let prev: Option<BlockHash> = added
                    .last()
                    .map(|h| h.hash)
                    .or_else(|| self.headers.last().map(|h| h.hash));
                if let Some(prev) = prev {
                    if Hash32::from(block.header.prev) != prev {
                        // The node switched branches while we read it.
                        reorged = true;
                        break;
                    }
                }
                let bytes = block.encode_header();
                self.index_block(&txn, height, hash, &block, &bytes)?;
                added.push(HeaderEntry { hash, bytes });
            }
            txn.commit()?;
            let count = added.len();
            self.headers.extend(added);
            if count > 0 {
                changed = true;
                info!(
                    "indexed {} block(s), now at height {}",
                    count,
                    self.headers.len() - 1
                );
            }
            if reorged {
                info!("the node changed branches while indexing; checking for a rollback");
            }
        }
        if changed {
            self.generation += 1;
            return Ok(false);
        }
        // Explorer data is not used by Electrum methods, so filling it in
        // does not bump the generation.
        let backfilled = self.backfill(daemon, exit_flag)?;
        Ok(!backfilled)
    }

    fn meta_u64(txn: &redb::WriteTransaction, key: &str) -> Result<u64> {
        let meta = txn.open_table(META)?;
        let value = meta.get(key)?.map(|v| v.value().to_vec());
        Ok(value
            .and_then(|v| v.try_into().ok())
            .map(u64::from_be_bytes)
            .unwrap_or(0))
    }

    /// Fills explorer tables for one batch of blocks indexed before they
    /// existed. Returns true when it did any work.
    fn backfill(&mut self, daemon: &Daemon, exit_flag: &ExitFlag) -> Result<bool> {
        let txn = self.db.begin_write()?;
        let next = Self::meta_u64(&txn, META_BACKFILL_NEXT)?;
        let end = std::cmp::min(
            Self::meta_u64(&txn, META_BACKFILL_END)?,
            self.headers.len() as u64,
        );
        if next >= end {
            return Ok(false);
        }
        exit_flag.poll()?;
        let stop = std::cmp::min(end, next + BATCH as u64);
        for height in next..stop {
            let hash = self.headers[height as usize].hash;
            let block = daemon.block(hash)?;
            let mut undo = Vec::new();
            self.index_extras(&txn, height, &block, &mut undo)?;
            let mut undo_table = txn.open_table(UNDO)?;
            let mut all = undo_table
                .get(height)?
                .map(|v| v.value().to_vec())
                .unwrap_or_default();
            all.extend_from_slice(&undo);
            undo_table.insert(height, all.as_slice())?;
        }
        txn.open_table(META)?
            .insert(META_BACKFILL_NEXT, stop.to_be_bytes().as_slice())?;
        txn.commit()?;
        if stop >= end {
            info!("explorer tables filled for blocks 0..{}", end);
        } else if stop % 1000 < BATCH as u64 {
            info!("explorer tables filled up to block {} of {}", stop, end);
        }
        Ok(true)
    }

    /// Explorer rows for one block: its stats, its non-coinbase transactions
    /// and the address text of every output. Prevouts come from `txout`,
    /// which already holds this block's outputs.
    fn index_extras(
        &self,
        txn: &redb::WriteTransaction,
        height: u64,
        block: &Block,
        undo: &mut Vec<u8>,
    ) -> Result<()> {
        let h32 = u32::try_from(height).context("height above u32")?;
        let txout = txn.open_table(TXOUT)?;
        let mut txs = txn.open_table(TXS)?;
        let mut addresses = txn.open_table(ADDRESSES)?;
        let mut stats = BlockStats {
            size: block.encode().len() as u32,
            txs: block.txs.len() as u32,
            ..BlockStats::default()
        };
        for (pos, tx) in block.txs.iter().enumerate() {
            let pos = pos as u32;
            let out_total: u64 = tx.outputs.iter().map(|o| o.value).sum();
            stats.outputs += tx.outputs.len() as u32;
            for out in &tx.outputs {
                if let Some(address) = crate::types::script_address(self.hrp, &out.script) {
                    let sh = crate::types::address_scripthash(&address);
                    addresses.insert(sh.0.as_slice(), address.as_bytes())?;
                }
            }
            if is_coinbase(tx) {
                stats.reward += out_total;
                if stats.miner.is_none() {
                    stats.miner = tx
                        .outputs
                        .iter()
                        .find_map(|o| output_scripthash(self.hrp, &o.script));
                }
                continue;
            }
            stats.inputs += tx.inputs.len() as u32;
            stats.volume += out_total;
            let mut in_total = 0u64;
            for input in &tx.inputs {
                let key = outpoint_key(&input.prev.txid.into(), input.prev.vout);
                if let Some(prev) = txout.get(key.as_slice())? {
                    in_total +=
                        u64::from_be_bytes(prev.value()[32..40].try_into().expect("8 bytes"));
                }
            }
            stats.fees += in_total.saturating_sub(out_total);
            let mut key = [0u8; 8];
            key[..4].copy_from_slice(&h32.to_be_bytes());
            key[4..].copy_from_slice(&pos.to_be_bytes());
            txs.insert(key.as_slice(), tx.txid().0.as_slice())?;
            push_undo(undo, T_TXS, &key);
        }
        txn.open_table(BLOCKSTATS)?
            .insert(height, stats.encode().as_slice())?;
        Ok(())
    }

    fn index_block(
        &self,
        txn: &redb::WriteTransaction,
        height: u64,
        hash: BlockHash,
        block: &Block,
        header: &[u8],
    ) -> Result<()> {
        let h32 = u32::try_from(height).context("height above u32")?;
        let mut funding = txn.open_table(FUNDING)?;
        let mut spending = txn.open_table(SPENDING)?;
        let mut txout = txn.open_table(TXOUT)?;
        let mut spent = txn.open_table(SPENT)?;
        let mut undo = Vec::new();

        for (pos, tx) in block.txs.iter().enumerate() {
            let pos = pos as u32;
            let txid: Txid = tx.txid().into();
            if !is_coinbase(tx) {
                for input in &tx.inputs {
                    let prev_key = outpoint_key(&input.prev.txid.into(), input.prev.vout);
                    let prev = txout.get(prev_key.as_slice())?.map(|v| v.value().to_vec());
                    match prev {
                        Some(prev) => {
                            let sh = &prev[..32];
                            if sh != [0u8; 32] {
                                let mut key = Vec::with_capacity(40);
                                key.extend_from_slice(sh);
                                key.extend_from_slice(&h32.to_be_bytes());
                                key.extend_from_slice(&pos.to_be_bytes());
                                spending.insert(key.as_slice(), txid.0.as_slice())?;
                                push_undo(&mut undo, T_SPENDING, &key);
                            }
                        }
                        None => warn!(
                            "block {} tx {} spends {}:{}, which the index does not have",
                            height,
                            txid,
                            Hash32::from(input.prev.txid),
                            input.prev.vout
                        ),
                    }
                    let mut value = [0u8; 36];
                    value[..32].copy_from_slice(&txid.0);
                    value[32..].copy_from_slice(&h32.to_be_bytes());
                    spent.insert(prev_key.as_slice(), value.as_slice())?;
                    push_undo(&mut undo, T_SPENT, &prev_key);
                }
            }
            for (vout, out) in tx.outputs.iter().enumerate() {
                let vout = vout as u32;
                let sh = output_scripthash(self.hrp, &out.script);
                let key = outpoint_key(&txid, vout);
                let mut value = Vec::with_capacity(44);
                value.extend_from_slice(&sh.unwrap_or_default().0);
                value.extend_from_slice(&out.value.to_be_bytes());
                value.extend_from_slice(&h32.to_be_bytes());
                txout.insert(key.as_slice(), value.as_slice())?;
                push_undo(&mut undo, T_TXOUT, &key);
                if let Some(sh) = sh {
                    let mut fkey = Vec::with_capacity(44);
                    fkey.extend_from_slice(&sh.0);
                    fkey.extend_from_slice(&h32.to_be_bytes());
                    fkey.extend_from_slice(&pos.to_be_bytes());
                    fkey.extend_from_slice(&vout.to_be_bytes());
                    let mut fvalue = Vec::with_capacity(40);
                    fvalue.extend_from_slice(&txid.0);
                    fvalue.extend_from_slice(&out.value.to_be_bytes());
                    funding.insert(fkey.as_slice(), fvalue.as_slice())?;
                    push_undo(&mut undo, T_FUNDING, &fkey);
                }
            }
        }

        // index_extras opens these tables itself; redb allows one handle each.
        drop((funding, spending, txout, spent));
        self.index_extras(txn, height, block, &mut undo)?;
        let mut headers = txn.open_table(HEADERS)?;
        let mut row = Vec::with_capacity(32 + header.len());
        row.extend_from_slice(&hash.0);
        row.extend_from_slice(header);
        headers.insert(height, row.as_slice())?;
        txn.open_table(UNDO)?.insert(height, undo.as_slice())?;
        Ok(())
    }

    fn rollback(&mut self, height: u64) -> Result<()> {
        ensure!(
            Some(height) == self.tip_height(),
            "rollback of {} is not the tip",
            height
        );
        let txn = self.db.begin_write()?;
        {
            let undo = txn
                .open_table(UNDO)?
                .remove(height)?
                .map(|v| v.value().to_vec())
                .ok_or_else(|| anyhow!("no undo data for block {}", height))?;
            let mut funding = txn.open_table(FUNDING)?;
            let mut spending = txn.open_table(SPENDING)?;
            let mut txout = txn.open_table(TXOUT)?;
            let mut spent = txn.open_table(SPENT)?;
            let mut txs = txn.open_table(TXS)?;
            let mut rest = undo.as_slice();
            while !rest.is_empty() {
                ensure!(
                    rest.len() >= 3,
                    "undo data for block {} is cut short",
                    height
                );
                let table = rest[0];
                let len = u16::from_be_bytes([rest[1], rest[2]]) as usize;
                ensure!(
                    rest.len() >= 3 + len,
                    "undo data for block {} is cut short",
                    height
                );
                let key = &rest[3..3 + len];
                match table {
                    T_FUNDING => drop(funding.remove(key)?),
                    T_SPENDING => drop(spending.remove(key)?),
                    T_TXOUT => drop(txout.remove(key)?),
                    T_SPENT => drop(spent.remove(key)?),
                    T_TXS => drop(txs.remove(key)?),
                    other => bail!("undo data for block {} has table {}", height, other),
                }
                rest = &rest[3 + len..];
            }
            txn.open_table(HEADERS)?.remove(height)?;
            txn.open_table(BLOCKSTATS)?.remove(height)?;
        }
        txn.commit()?;
        let old = self.headers.pop().expect("tip");
        info!("rolled back block {} ({}) after a reorg", height, old.hash);
        Ok(())
    }

    /// Every output that ever paid `sh`, in chain order.
    pub fn funding(&self, sh: &ScriptHash) -> Result<Vec<Funding>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(FUNDING)?;
        let (start, end) = prefix_range(&sh.0);
        let mut rows = Vec::new();
        for row in table.range(start.as_slice()..end.as_slice())? {
            let (key, value) = row?;
            let (key, value) = (key.value(), value.value());
            rows.push(Funding {
                height: be32(&key[32..36]),
                pos: be32(&key[36..40]),
                vout: be32(&key[40..44]),
                txid: Hash32::from_slice(&value[..32]).expect("32 bytes"),
                value: u64::from_be_bytes(value[32..40].try_into().expect("8 bytes")),
            });
        }
        Ok(rows)
    }

    /// Every confirmed transaction that spent from `sh`: (height, position, txid).
    pub fn spending(&self, sh: &ScriptHash) -> Result<Vec<(u32, u32, Txid)>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SPENDING)?;
        let (start, end) = prefix_range(&sh.0);
        let mut rows = Vec::new();
        for row in table.range(start.as_slice()..end.as_slice())? {
            let (key, value) = row?;
            let (key, value) = (key.value(), value.value());
            rows.push((
                be32(&key[32..36]),
                be32(&key[36..40]),
                Hash32::from_slice(value).expect("32 bytes"),
            ));
        }
        Ok(rows)
    }

    /// The confirmed spender of an outpoint, if any.
    pub fn spent_by(&self, txid: &Txid, vout: u32) -> Result<Option<(Txid, u32)>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(SPENT)?;
        let key = outpoint_key(txid, vout);
        Ok(table.get(key.as_slice())?.map(|v| {
            let v = v.value();
            (
                Hash32::from_slice(&v[..32]).expect("32 bytes"),
                be32(&v[32..36]),
            )
        }))
    }

    /// A confirmed output, spent or not.
    pub fn prevout(&self, txid: &Txid, vout: u32) -> Result<Option<PrevOut>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(TXOUT)?;
        let key = outpoint_key(txid, vout);
        Ok(table.get(key.as_slice())?.map(|v| {
            let v = v.value();
            let sh = Hash32::from_slice(&v[..32]).expect("32 bytes");
            PrevOut {
                scripthash: (sh != Hash32::default()).then_some(sh),
                value: u64::from_be_bytes(v[32..40].try_into().expect("8 bytes")),
            }
        }))
    }

    /// Explorer stats for blocks `from..=to` that have them, in height order.
    pub fn block_stats(&self, from: u64, to: u64) -> Result<Vec<(u64, BlockStats)>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(BLOCKSTATS)?;
        let mut rows = Vec::new();
        for row in table.range(from..=to)? {
            let (height, value) = row?;
            if let Some(stats) = BlockStats::decode(value.value()) {
                rows.push((height.value(), stats));
            }
        }
        Ok(rows)
    }

    /// Whether the explorer backfill has finished (all blocks have stats).
    pub fn explorer_ready(&self) -> Result<bool> {
        let txn = self.db.begin_read()?;
        let meta = txn.open_table(META)?;
        let get = |key: &str| -> Result<u64> {
            Ok(meta
                .get(key)?
                .and_then(|v| v.value().try_into().ok())
                .map(u64::from_be_bytes)
                .unwrap_or(0))
        };
        Ok(get(META_BACKFILL_NEXT)? >= get(META_BACKFILL_END)?)
    }

    /// Confirmed non-coinbase transactions, newest first.
    pub fn recent_txs(&self, offset: usize, limit: usize) -> Result<Vec<TxRef>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(TXS)?;
        let mut rows = Vec::new();
        for row in table.iter()?.rev().skip(offset).take(limit) {
            let (key, value) = row?;
            let key = key.value();
            rows.push(TxRef {
                height: be32(&key[..4]),
                pos: be32(&key[4..8]),
                txid: Hash32::from_slice(value.value()).expect("32 bytes"),
            });
        }
        Ok(rows)
    }

    /// Number of confirmed non-coinbase transactions.
    pub fn tx_total(&self) -> Result<u64> {
        let txn = self.db.begin_read()?;
        Ok(txn.open_table(TXS)?.len()?)
    }

    pub fn address_of(&self, sh: &ScriptHash) -> Result<Option<String>> {
        let txn = self.db.begin_read()?;
        let table = txn.open_table(ADDRESSES)?;
        Ok(table
            .get(sh.0.as_slice())?
            .map(|v| String::from_utf8_lossy(v.value()).into_owned()))
    }

    /// Confirmed unspent value per script hash: (balance, unspent outputs).
    /// Outputs without an address (treasury, honeypot, notes) are left out.
    pub fn balances(&self) -> Result<std::collections::HashMap<ScriptHash, (u64, u32)>> {
        let txn = self.db.begin_read()?;
        let txout = txn.open_table(TXOUT)?;
        let spent = txn.open_table(SPENT)?;
        let mut sums = std::collections::HashMap::new();
        for row in txout.iter()? {
            let (key, value) = row?;
            let value = value.value();
            let sh = Hash32::from_slice(&value[..32]).expect("32 bytes");
            if sh == Hash32::default() || spent.get(key.value())?.is_some() {
                continue;
            }
            let amount = u64::from_be_bytes(value[32..40].try_into().expect("8 bytes"));
            let entry = sums.entry(sh).or_insert((0u64, 0u32));
            entry.0 += amount;
            entry.1 += 1;
        }
        Ok(sums)
    }

    pub fn height_of(&self, hash: &BlockHash) -> Option<u64> {
        // Recent blocks are the ones asked about most.
        self.headers
            .iter()
            .rposition(|h| h.hash == *hash)
            .map(|h| h as u64)
    }
}

fn be32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes(bytes.try_into().expect("4 bytes"))
}

/// Keys starting with `prefix`: [prefix, prefix + 1).
fn prefix_range(prefix: &[u8; 32]) -> (Vec<u8>, Vec<u8>) {
    let start = prefix.to_vec();
    let mut end = prefix.to_vec();
    for i in (0..end.len()).rev() {
        if end[i] == 0xff {
            end[i] = 0;
        } else {
            end[i] += 1;
            return (start, end);
        }
    }
    // All 0xff: everything after start.
    (start, vec![0xff; 45])
}
