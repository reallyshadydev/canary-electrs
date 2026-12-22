//! Merkle proofs for Canary blocks.
//!
//! Canary's tree (canary-consensus `merkle_root`): each parent is
//! SHA3("canary-merkle-v1", left || right); a level with an odd count is padded
//! with the all-zero hash (not a copy of the last entry, as in Bitcoin).

use canary_primitives::Hash;

use crate::types::{Hash32, Txid};

pub(crate) struct Proof {
    proof: Vec<Hash32>,
    position: usize,
}

fn parent(left: &Hash32, right: &Hash32) -> Hash32 {
    Hash::sha3(b"canary-merkle-v1", &[&left.0, &right.0]).into()
}

impl Proof {
    pub(crate) fn create(txids: &[Txid], position: usize) -> Self {
        assert!(position < txids.len(), "position {} out of range", position);
        let mut level: Vec<Hash32> = txids.to_vec();
        let mut index = position;
        let mut proof = Vec::new();
        while level.len() > 1 {
            if level.len() % 2 == 1 {
                level.push(Hash32::default());
            }
            proof.push(level[index ^ 1]);
            level = level
                .chunks(2)
                .map(|pair| parent(&pair[0], &pair[1]))
                .collect();
            index /= 2;
        }
        Self { proof, position }
    }

    pub(crate) fn to_hex(&self) -> Vec<String> {
        self.proof.iter().map(|node| node.to_hex()).collect()
    }

    pub(crate) fn position(&self) -> usize {
        self.position
    }

    /// Root from a txid and this proof. Clients do the same to check it.
    #[cfg(test)]
    pub(crate) fn root(&self, txid: Txid) -> Hash32 {
        let mut node = txid;
        let mut index = self.position;
        for sibling in &self.proof {
            node = if index % 2 == 0 {
                parent(&node, sibling)
            } else {
                parent(sibling, &node)
            };
            index /= 2;
        }
        node
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proofs_match_consensus_root() {
        for count in 1..=17u8 {
            let txids: Vec<Txid> = (0..count).map(|i| Hash32([i + 1; 32])).collect();
            let hashes: Vec<Hash> = txids.iter().map(|t| Hash::from(*t)).collect();
            let root: Hash32 = canary_consensus::merkle_root(&hashes).into();
            for position in 0..txids.len() {
                let proof = Proof::create(&txids, position);
                assert_eq!(
                    proof.root(txids[position]),
                    root,
                    "count {count} pos {position}"
                );
            }
        }
    }
}
