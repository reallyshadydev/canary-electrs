//! The node's mempool, resolved against the index.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::Result;
use canary_consensus::Tx;
use serde::ser::{Serialize, SerializeSeq, Serializer};

use crate::{
    daemon::Daemon,
    index::{outpoint_key, Index},
    metrics::{Gauge, Metrics},
    types::{output_scripthash, ScriptHash, Txid},
};

pub(crate) struct Entry {
    pub txid: Txid,
    pub tx: Tx,
    pub size: usize,
    /// None when an input could not be resolved.
    pub fee: Option<u64>,
    /// Spends an output of another mempool transaction.
    pub has_unconfirmed_inputs: bool,
    /// Outputs paying a script hash: (vout, scripthash, value).
    pub funding: Vec<(u32, ScriptHash, u64)>,
    /// Inputs spending from a script hash: (prev txid, prev vout, scripthash, value).
    pub spending: Vec<(Txid, u32, ScriptHash, u64)>,
}

#[derive(Default)]
pub(crate) struct FeeHistogram {
    /// (feathers per byte, total bytes at that rate or above, down to the next bin)
    bins: Vec<(u64, u64)>,
}

impl Serialize for FeeHistogram {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.bins.len()))?;
        for bin in &self.bins {
            seq.serialize_element(&[bin.0, bin.1])?;
        }
        seq.end()
    }
}

pub(crate) struct Mempool {
    entries: HashMap<Txid, Entry>,
    by_scripthash: HashMap<ScriptHash, BTreeSet<Txid>>,
    /// Outpoints spent by a mempool transaction -> the spender.
    spent: HashMap<[u8; 36], Txid>,
    histogram: FeeHistogram,
    /// Bumped whenever the mempool view changes.
    generation: u64,
    /// The index generation the view was resolved against.
    index_generation: u64,
    count: Gauge,
}

impl Mempool {
    pub fn new(metrics: &Metrics) -> Self {
        Self {
            entries: HashMap::new(),
            by_scripthash: HashMap::new(),
            spent: HashMap::new(),
            histogram: FeeHistogram::default(),
            generation: 0,
            index_generation: 0,
            count: metrics.gauge("mempool", "mempool transactions", "type"),
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn fees_histogram(&self) -> &FeeHistogram {
        &self.histogram
    }

    pub fn txids(&self) -> Vec<Txid> {
        self.entries.keys().copied().collect()
    }

    pub fn entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries.values()
    }

    /// An output of a mempool transaction: (script hash, value).
    pub fn output(&self, txid: &Txid, vout: u32) -> Option<(Option<ScriptHash>, u64)> {
        let entry = self.entries.get(txid)?;
        let out = entry.tx.outputs.get(vout as usize)?;
        let sh = entry
            .funding
            .iter()
            .find(|(n, _, _)| *n == vout)
            .map(|(_, sh, _)| *sh);
        Some((sh, out.value))
    }

    pub fn spender(&self, txid: &Txid, vout: u32) -> Option<Txid> {
        self.spent.get(&outpoint_key(txid, vout)).copied()
    }

    /// Mempool transactions touching `sh`.
    pub fn filter_by_scripthash(&self, sh: &ScriptHash) -> Vec<&Entry> {
        self.by_scripthash
            .get(sh)
            .map(|ids| ids.iter().filter_map(|id| self.entries.get(id)).collect())
            .unwrap_or_default()
    }

    pub fn sync(&mut self, daemon: &Daemon, index: &Index) -> Result<()> {
        let ids: HashSet<Txid> = daemon.mempool_txids()?.into_iter().collect();
        let before: HashSet<Txid> = self.entries.keys().copied().collect();
        let mut changed = false;
        // Transactions confirmed meanwhile are resolved against the new index;
        // re-resolve everything whenever the index moved.
        let removed: Vec<Txid> = before.difference(&ids).copied().collect();
        for txid in &removed {
            self.entries.remove(txid);
            changed = true;
        }
        let mut fresh = Vec::new();
        for txid in ids.difference(&before) {
            match daemon.raw_transaction(*txid) {
                Ok(Some(raw)) if raw.blockhash.is_none() => match Tx::decode(&raw.bytes) {
                    Ok(tx) => fresh.push((*txid, tx, raw.bytes.len())),
                    Err(e) => warn!("mempool tx {} does not decode: {:?}", txid, e),
                },
                Ok(_) => (), // confirmed or gone meanwhile
                Err(e) => warn!("failed to fetch mempool tx {}: {:#}", txid, e),
            }
        }
        for (txid, tx, size) in fresh {
            self.entries.insert(
                txid,
                Entry {
                    txid,
                    tx,
                    size,
                    fee: None,
                    has_unconfirmed_inputs: false,
                    funding: Vec::new(),
                    spending: Vec::new(),
                },
            );
            changed = true;
        }
        if changed || index.generation() != self.index_generation {
            self.resolve(index)?;
            self.index_generation = index.generation();
            self.generation += 1;
        }
        self.count.set("count", self.entries.len() as f64);
        Ok(())
    }

    fn resolve(&mut self, index: &Index) -> Result<()> {
        let hrp = index.hrp();
        // Outputs of mempool transactions, for chains of unconfirmed spends.
        let outputs: HashMap<[u8; 36], (Option<ScriptHash>, u64)> = self
            .entries
            .values()
            .flat_map(|e| {
                e.tx.outputs.iter().enumerate().map(move |(vout, out)| {
                    (
                        outpoint_key(&e.txid, vout as u32),
                        (output_scripthash(hrp, &out.script), out.value),
                    )
                })
            })
            .collect();

        self.by_scripthash.clear();
        self.spent.clear();
        let mut rates = Vec::new();
        for entry in self.entries.values_mut() {
            entry.funding.clear();
            entry.spending.clear();
            entry.has_unconfirmed_inputs = false;
            let mut input_value = Some(0u64);
            for input in &entry.tx.inputs {
                let prev_txid: Txid = input.prev.txid.into();
                let key = outpoint_key(&prev_txid, input.prev.vout);
                self.spent.insert(key, entry.txid);
                let prev = match outputs.get(&key) {
                    Some(found) => {
                        entry.has_unconfirmed_inputs = true;
                        Some(*found)
                    }
                    None => index
                        .prevout(&prev_txid, input.prev.vout)?
                        .map(|p| (p.scripthash, p.value)),
                };
                match prev {
                    Some((sh, value)) => {
                        input_value = input_value.map(|v| v + value);
                        if let Some(sh) = sh {
                            entry.spending.push((prev_txid, input.prev.vout, sh, value));
                            self.by_scripthash.entry(sh).or_default().insert(entry.txid);
                        }
                    }
                    None => input_value = None,
                }
            }
            for (vout, out) in entry.tx.outputs.iter().enumerate() {
                if let Some(sh) = output_scripthash(hrp, &out.script) {
                    entry.funding.push((vout as u32, sh, out.value));
                    self.by_scripthash.entry(sh).or_default().insert(entry.txid);
                }
            }
            let output_value: u64 = entry.tx.outputs.iter().map(|o| o.value).sum();
            entry.fee = input_value.and_then(|i| i.checked_sub(output_value));
            if let Some(fee) = entry.fee {
                rates.push((fee / entry.size.max(1) as u64, entry.size as u64));
            }
        }

        // Electrum-style histogram: bins of at least 100 kB, highest rate first.
        rates.sort_unstable_by_key(|r| std::cmp::Reverse(r.0));
        let mut bins = Vec::new();
        let mut acc = 0u64;
        for (rate, size) in rates {
            acc += size;
            if acc >= 100_000 {
                bins.push((rate, acc));
                acc = 0;
            }
        }
        if acc > 0 {
            bins.push((0, acc));
        }
        self.histogram = FeeHistogram { bins };
        Ok(())
    }
}
