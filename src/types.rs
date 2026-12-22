use std::fmt;
use std::str::FromStr;

use canary_consensus::Script;
use serde::{de, Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};

/// The different authentication methods for the client.
#[derive(Clone, Debug, Hash, Eq, PartialEq, Ord, PartialOrd)]
pub enum Auth {
    UserPass(String, String),
    CookieFile(std::path::PathBuf),
}

/// A 32-byte hash shown as plain hex, in the byte order the Canary node uses
/// (no reversal, unlike Bitcoin).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Hash32(pub [u8; 32]);

impl Hash32 {
    pub fn to_hex(self) -> String {
        hex::encode(self.0)
    }

    pub fn from_slice(bytes: &[u8]) -> Option<Self> {
        <[u8; 32]>::try_from(bytes).ok().map(Hash32)
    }
}

impl From<canary_primitives::Hash> for Hash32 {
    fn from(hash: canary_primitives::Hash) -> Self {
        Hash32(hash.0)
    }
}

impl From<Hash32> for canary_primitives::Hash {
    fn from(hash: Hash32) -> Self {
        canary_primitives::Hash(hash.0)
    }
}

impl fmt::Display for Hash32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for Hash32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl FromStr for Hash32 {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let bytes = hex::decode(text).map_err(|e| anyhow!("bad hex {:?}: {}", text, e))?;
        Hash32::from_slice(&bytes).ok_or_else(|| anyhow!("expected 32 bytes, got {}", bytes.len()))
    }
}

impl Serialize for Hash32 {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for Hash32 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(de::Error::custom)
    }
}

/// Transaction id.
pub type Txid = Hash32;
/// Block hash.
pub type BlockHash = Hash32;
/// Electrum "script hash": SHA-256 of the lowercase address text.
pub type ScriptHash = Hash32;

/// The address an output pays, or `None` for outputs without one
/// (notes, null outputs, and anything else `script_address` does not name).
pub fn script_address(hrp: &str, script: &Script) -> Option<String> {
    canary_consensus::script_address(hrp, script).map(|address| address.to_lowercase())
}

/// Script hash of an address. Clients compute the same:
/// `sha256(address.lower().encode()).hexdigest()`.
pub fn address_scripthash(address: &str) -> ScriptHash {
    let digest = Sha256::digest(address.trim().to_lowercase().as_bytes());
    Hash32(digest.into())
}

/// Script hash of an output, if it pays an address.
pub fn output_scripthash(hrp: &str, script: &Script) -> Option<ScriptHash> {
    script_address(hrp, script).map(|address| address_scripthash(&address))
}

/// Electrum status hash, hex of SHA-256 over "txid:height:" for every entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct StatusHash(pub Hash32);

impl Serialize for StatusHash {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

pub fn sha256(data: &[u8]) -> Hash32 {
    Hash32(Sha256::digest(data).into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scripthash_ignores_case_and_spaces() {
        let a = address_scripthash("canary1qqqexample");
        let b = address_scripthash(" CANARY1QQQEXAMPLE ");
        assert_eq!(a, b);
        assert_eq!(
            a.to_hex(),
            hex::encode(Sha256::digest(b"canary1qqqexample"))
        );
    }

    #[test]
    fn hash_hex_round_trip() {
        let hash = Hash32([7u8; 32]);
        let text = serde_json::to_string(&hash).unwrap();
        let back: Hash32 = serde_json::from_str(&text).unwrap();
        assert_eq!(hash, back);
        assert!("00".parse::<Hash32>().is_err());
    }
}
