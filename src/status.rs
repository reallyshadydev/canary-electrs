//! Per-scripthash state: history, unspent outputs, balance and status hash.

use std::collections::HashSet;

use anyhow::Result;

use crate::{
    index::Index,
    mempool::Mempool,
    types::{sha256, ScriptHash, StatusHash, Txid},
};

/// One history row as Electrum shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct HistoryEntry {
    pub tx_hash: Txid,
    /// Block height; 0 in the mempool, -1 in the mempool with unconfirmed inputs.
    pub height: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fee: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct UnspentEntry {
    pub tx_hash: Txid,
    pub tx_pos: u32,
    pub height: u64,
    /// Feathers.
    pub value: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Balance {
    /// Feathers in confirmed, unspent outputs.
    pub confirmed: u64,
    /// Mempool change in feathers (negative when the mempool spends).
    pub unconfirmed: i64,
}

#[derive(Clone)]
pub struct ScriptHashStatus {
    scripthash: ScriptHash,
    seen: Option<(u64, u64)>,
    history: Vec<HistoryEntry>,
    unspent: Vec<UnspentEntry>,
    balance: Balance,
    statushash: Option<StatusHash>,
}

impl ScriptHashStatus {
    pub fn new(scripthash: ScriptHash) -> Self {
        Self {
            scripthash,
            seen: None,
            history: Vec::new(),
            unspent: Vec::new(),
            balance: Balance::default(),
            statushash: None,
        }
    }

    pub(crate) fn get_history(&self) -> &[HistoryEntry] {
        &self.history
    }

    pub(crate) fn get_unspent(&self) -> Vec<UnspentEntry> {
        self.unspent.clone()
    }

    pub(crate) fn get_balance(&self) -> Balance {
        self.balance.clone()
    }

    pub fn statushash(&self) -> Option<StatusHash> {
        self.statushash
    }

    /// Recomputes from the index and mempool, unless neither changed since.
    pub(crate) fn sync(&mut self, index: &Index, mempool: &Mempool) -> Result<()> {
        let now = (index.generation(), mempool.generation());
        if self.seen == Some(now) {
            return Ok(());
        }
        let sh = self.scripthash;
        let funding = index.funding(&sh)?;
        let spending = index.spending(&sh)?;

        // Confirmed history in chain order, each transaction once.
        let mut rows: Vec<(u32, u32, Txid)> = funding
            .iter()
            .map(|f| (f.height, f.pos, f.txid))
            .chain(spending)
            .collect();
        rows.sort_unstable();
        rows.dedup();
        let mut history: Vec<HistoryEntry> = rows
            .into_iter()
            .map(|(height, _pos, txid)| HistoryEntry {
                tx_hash: txid,
                height: height as i64,
                fee: None,
            })
            .collect();

        let mut unspent = Vec::new();
        let mut confirmed = 0u64;
        for f in &funding {
            if index.spent_by(&f.txid, f.vout)?.is_some() {
                continue;
            }
            confirmed += f.value;
            if mempool.spender(&f.txid, f.vout).is_none() {
                unspent.push(UnspentEntry {
                    tx_hash: f.txid,
                    tx_pos: f.vout,
                    height: f.height as u64,
                    value: f.value,
                });
            }
        }

        let mut unconfirmed = 0i64;
        // Right after a block, the mempool copy can still hold transactions the
        // index has just confirmed; count those once, as confirmed.
        let confirmed_txids: HashSet<Txid> = history.iter().map(|h| h.tx_hash).collect();
        let mut pending: Vec<_> = mempool
            .filter_by_scripthash(&sh)
            .into_iter()
            .filter(|e| !confirmed_txids.contains(&e.txid))
            .collect();
        pending.sort_by_key(|e| (!e.has_unconfirmed_inputs, e.txid));
        for entry in pending {
            for (vout, out_sh, value) in &entry.funding {
                if *out_sh != sh {
                    continue;
                }
                unconfirmed += *value as i64;
                if mempool.spender(&entry.txid, *vout).is_none() {
                    unspent.push(UnspentEntry {
                        tx_hash: entry.txid,
                        tx_pos: *vout,
                        height: 0,
                        value: *value,
                    });
                }
            }
            for (_, _, in_sh, value) in &entry.spending {
                if *in_sh == sh {
                    unconfirmed -= *value as i64;
                }
            }
            history.push(HistoryEntry {
                tx_hash: entry.txid,
                height: if entry.has_unconfirmed_inputs { -1 } else { 0 },
                fee: entry.fee,
            });
        }

        self.statushash = status_hash(&history);
        self.history = history;
        self.unspent = unspent;
        self.balance = Balance {
            confirmed,
            unconfirmed,
        };
        self.seen = Some(now);
        Ok(())
    }
}

/// Electrum status: SHA-256 of "txid:height:" for each row; none for no history.
pub(crate) fn status_hash(history: &[HistoryEntry]) -> Option<StatusHash> {
    if history.is_empty() {
        return None;
    }
    let mut text = String::with_capacity(history.len() * 72);
    for entry in history {
        text.push_str(&entry.tx_hash.to_hex());
        text.push(':');
        text.push_str(&entry.height.to_string());
        text.push(':');
    }
    Some(StatusHash(sha256(text.as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Hash32;

    #[test]
    fn status_hash_follows_electrum() {
        assert_eq!(status_hash(&[]), None);
        let txid = Hash32([0xab; 32]);
        let entry = HistoryEntry {
            tx_hash: txid,
            height: 7,
            fee: None,
        };
        let text = format!("{}:7:", txid.to_hex());
        assert_eq!(
            status_hash(&[entry]),
            Some(StatusHash(sha256(text.as_bytes())))
        );
    }
}
