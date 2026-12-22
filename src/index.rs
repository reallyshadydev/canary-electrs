//! Address index of the Canary chain, stored in redb.
//!
//! Tables (all keys big-endian so they sort by height and position):
//! - `headers`:  height -> block hash (32) ++ encoded header
//! - `funding`:  scripthash ++ height ++ tx position ++ vout -> txid ++ value
//! - `spending`: scripthash ++ height ++ tx position -> txid
//! - `txout`:    txid ++ vout -> scripthash (zero if no address) ++ value ++ height
//! - `spent`:    txid ++ vout -> spending txid ++ height
//! - `undo`:     height -> every key that block added, to roll it back on a reorg

use std::path::Path;

use anyhow::{Context, Result};
use canary_consensus::{is_coinbase, Block};
use redb::{Database, ReadableTable, TableDefinition};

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

const T_FUNDING: u8 = 1;
const T_SPENDING: u8 = 2;
const T_TXOUT: u8 = 3;
const T_SPENT: u8 = 4;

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
        }
        Ok(!changed)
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
                    other => bail!("undo data for block {} has table {}", height, other),
                }
                rest = &rest[3 + len..];
            }
            txn.open_table(HEADERS)?.remove(height)?;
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
