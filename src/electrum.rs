use anyhow::{bail, Context, Result};
use rayon::prelude::*;
use serde_derive::Deserialize;
use serde_json::{self, json, Value};

use std::collections::{hash_map::Entry, HashMap};
use std::fmt;
use std::iter::FromIterator;
use std::net::SocketAddr;
use std::str::FromStr;

use crate::{
    config::{Config, ELECTRS_VERSION},
    daemon::{node_error, Daemon, NodeError},
    merkle::Proof,
    metrics::{self, Histogram, Metrics},
    signals::Signal,
    status::ScriptHashStatus,
    tracker::Tracker,
    types::{address_scripthash, BlockHash, ScriptHash, Txid},
};

const PROTOCOL_VERSION: &str = "1.4";
const UNKNOWN_FEE: isize = -1; // (allowed by Electrum protocol)
const MAX_HEADERS: usize = 2016;

const UNSUBSCRIBED_QUERY_MESSAGE: &str = "your wallet uses less efficient method of querying electrs, consider contacting the developer of your wallet. Reason:";

/// Per-client Electrum protocol state
#[derive(Default)]
pub struct Client {
    tip: Option<BlockHash>,
    scripthashes: HashMap<ScriptHash, ScriptHashStatus>,
}

#[derive(Deserialize)]
struct Request {
    id: Value,
    method: String,

    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Requests {
    Single(Request),
    Batch(Vec<Request>),
}

#[derive(Deserialize, Debug, PartialEq, Eq)]
#[serde(untagged)]
enum VersionRequest {
    Single(String),
    MinMax(String, String),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TxGetArgs {
    Txid((Txid,)),
    TxidVerbose(Txid, bool),
}

impl From<&TxGetArgs> for (Txid, bool) {
    fn from(args: &TxGetArgs) -> Self {
        match args {
            TxGetArgs::Txid((txid,)) => (*txid, false),
            TxGetArgs::TxidVerbose(txid, verbose) => (*txid, *verbose),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum TxFromPosArgs {
    HeightPos((usize, usize)),
    HeightPosMerkle((usize, usize, bool)),
}

impl From<&TxFromPosArgs> for (usize, usize, bool) {
    fn from(args: &TxFromPosArgs) -> Self {
        match args {
            TxFromPosArgs::HeightPos((height, tx_pos)) => (*height, *tx_pos, false),
            TxFromPosArgs::HeightPosMerkle(args) => *args,
        }
    }
}

enum StandardError {
    ParseError,
    InvalidRequest,
    MethodNotFound,
    InvalidParams,
}

enum RpcError {
    // JSON-RPC spec errors
    Standard(StandardError),
    // Electrum-specific errors
    BadRequest(anyhow::Error),
    DaemonError(NodeError),
}

impl RpcError {
    fn to_value(&self) -> Value {
        match self {
            RpcError::Standard(err) => match err {
                StandardError::ParseError => json!({"code": -32700, "message": "parse error"}),
                StandardError::InvalidRequest => {
                    json!({"code": -32600, "message": "invalid request"})
                }
                StandardError::MethodNotFound => {
                    json!({"code": -32601, "message": "method not found"})
                }
                StandardError::InvalidParams => {
                    json!({"code": -32602, "message": "invalid params"})
                }
            },
            RpcError::BadRequest(err) => json!({"code": 1, "message": err.to_string()}),
            RpcError::DaemonError(err) => json!({"code": 2, "message": err.message}),
        }
    }
}

/// Electrum RPC handler
pub struct Rpc {
    tracker: Tracker,
    rpc_duration: Histogram,
    daemon: Daemon,
    signal: Signal,
    banner: String,
    hrp: &'static str,
    addr: SocketAddr,
}

impl Rpc {
    /// Perform initial index sync (may take a while on first run).
    pub fn new(config: &Config, metrics: Metrics) -> Result<Self> {
        let rpc_duration = metrics.histogram_vec(
            "rpc_duration",
            "RPC duration (in seconds)",
            "method",
            metrics::default_duration_buckets(),
        );

        let signal = Signal::new();
        let daemon = Daemon::connect(config, signal.exit_flag())?;
        let tracker = Tracker::new(config, metrics, &daemon)?;
        Ok(Self {
            tracker,
            rpc_duration,
            daemon,
            signal,
            banner: config.server_banner.clone(),
            hrp: config.network.hrp(),
            addr: config.electrum_rpc_addr,
        })
    }

    pub(crate) fn signal(&self) -> &Signal {
        &self.signal
    }

    pub fn sync(&mut self) -> Result<bool> {
        self.tracker.sync(&self.daemon, self.signal.exit_flag())
    }

    pub fn update_client(&self, client: &mut Client) -> Result<Vec<String>> {
        let mut notifications = client
            .scripthashes
            .par_iter_mut()
            .filter_map(|(scripthash, status)| -> Option<Result<Value>> {
                match self.tracker.update_scripthash_status(status) {
                    Ok(true) => Some(Ok(notification(
                        "blockchain.scripthash.subscribe",
                        &[json!(scripthash), json!(status.statushash())],
                    ))),
                    Ok(false) => None, // statushash is the same
                    Err(e) => Some(Err(e)),
                }
            })
            .collect::<Result<Vec<Value>>>()
            .context("failed to update status")?;

        if let Some(old_tip) = client.tip {
            if let Some((height, tip)) = self.tracker.tip() {
                if old_tip != tip.hash {
                    client.tip = Some(tip.hash);
                    notifications.push(notification(
                        "blockchain.headers.subscribe",
                        &[json!({"hex": hex::encode(&tip.bytes), "height": height})],
                    ));
                }
            }
        }
        Ok(notifications.into_iter().map(|v| v.to_string()).collect())
    }

    fn headers_subscribe(&self, client: &mut Client) -> Result<Value> {
        let (height, tip) = self
            .tracker
            .tip()
            .ok_or_else(|| anyhow!("no blocks indexed yet"))?;
        client.tip = Some(tip.hash);
        Ok(json!({"hex": hex::encode(&tip.bytes), "height": height}))
    }

    fn block_header(&self, (height,): (usize,)) -> Result<Value> {
        match self.tracker.headers().get(height) {
            None => bail!("no header at {}", height),
            Some(header) => Ok(json!(hex::encode(&header.bytes))),
        }
    }

    /// Canary headers vary in length (they carry the proof vector), so the
    /// headers also come as a list. `hex` is the same headers back to back.
    fn block_headers(&self, (start_height, count): (usize, usize)) -> Result<Value> {
        let headers: Vec<String> = self
            .tracker
            .headers()
            .iter()
            .skip(start_height)
            .take(std::cmp::min(count, MAX_HEADERS))
            .map(|h| hex::encode(&h.bytes))
            .collect();
        Ok(json!({
            "count": headers.len(),
            "hex": String::from_iter(headers.iter().map(String::as_str)),
            "headers": headers,
            "max": MAX_HEADERS,
        }))
    }

    /// CANARY per kB: the node's relay fee. Canary has no fee estimator yet.
    fn estimate_fee(&self, (_nblocks,): (u16,)) -> Result<Value> {
        match self.daemon.relay_fee_per_byte() {
            Ok(rate) => Ok(json!(per_kb(rate))),
            Err(_) => Ok(json!(UNKNOWN_FEE)),
        }
    }

    fn relayfee(&self) -> Result<Value> {
        Ok(json!(per_kb(self.daemon.relay_fee_per_byte()?)))
    }

    fn status_for<'a>(
        &self,
        client: &'a Client,
        scripthash: &ScriptHash,
        method: &str,
    ) -> Result<std::borrow::Cow<'a, ScriptHashStatus>> {
        match client.scripthashes.get(scripthash) {
            Some(status) => Ok(std::borrow::Cow::Borrowed(status)),
            None => {
                debug!(
                    "{} {} called for unsubscribed scripthash",
                    UNSUBSCRIBED_QUERY_MESSAGE, method
                );
                Ok(std::borrow::Cow::Owned(self.new_status(*scripthash)?))
            }
        }
    }

    fn scripthash_get_balance(&self, client: &Client, scripthash: &ScriptHash) -> Result<Value> {
        let status = self.status_for(client, scripthash, "get_balance")?;
        Ok(json!(self.tracker.get_balance(&status)))
    }

    fn scripthash_get_history(&self, client: &Client, scripthash: &ScriptHash) -> Result<Value> {
        let status = self.status_for(client, scripthash, "get_history")?;
        Ok(json!(status.get_history()))
    }

    fn scripthash_list_unspent(&self, client: &Client, scripthash: &ScriptHash) -> Result<Value> {
        let status = self.status_for(client, scripthash, "listunspent")?;
        Ok(json!(self.tracker.get_unspent(&status)))
    }

    fn scripthash_subscribe(&self, client: &mut Client, scripthash: &ScriptHash) -> Result<Value> {
        self.scripthashes_subscribe(client, &[*scripthash])
            .next()
            .unwrap()
    }

    fn scripthash_unsubscribe(
        &self,
        client: &mut Client,
        scripthash: &ScriptHash,
    ) -> Result<Value> {
        let removed = client.scripthashes.remove(scripthash).is_some();
        Ok(json!(removed))
    }

    fn scripthashes_subscribe<'a>(
        &self,
        client: &'a mut Client,
        scripthashes: &'a [ScriptHash],
    ) -> impl Iterator<Item = Result<Value>> + 'a {
        let new_scripthashes: Vec<ScriptHash> = scripthashes
            .iter()
            .copied()
            .filter(|scripthash| !client.scripthashes.contains_key(scripthash))
            .collect();

        let mut results: HashMap<ScriptHash, Result<ScriptHashStatus>> = new_scripthashes
            .into_par_iter()
            .map(|scripthash| (scripthash, self.new_status(scripthash)))
            .collect();

        scripthashes.iter().map(move |scripthash| {
            let statushash = match client.scripthashes.entry(*scripthash) {
                Entry::Occupied(e) => e.get().statushash(),
                Entry::Vacant(e) => {
                    let status = results
                        .remove(scripthash)
                        .expect("missing scripthash status")?; // return an error for failed subscriptions
                    e.insert(status).statushash()
                }
            };
            Ok(json!(statushash))
        })
    }

    fn new_status(&self, scripthash: ScriptHash) -> Result<ScriptHashStatus> {
        let mut status = ScriptHashStatus::new(scripthash);
        self.tracker.update_scripthash_status(&mut status)?;
        Ok(status)
    }

    /// Script hash of a Canary address on this server's network.
    fn address_scripthash(&self, address: &str) -> Result<ScriptHash> {
        let lower = address.trim().to_lowercase();
        ensure!(
            lower.starts_with(&format!("{}1", self.hrp)),
            "{:?} is not a {} address",
            address,
            self.hrp
        );
        Ok(address_scripthash(&lower))
    }

    fn transaction_broadcast(&self, (tx_hex,): &(String,)) -> Result<Value> {
        let txid = self.daemon.broadcast(tx_hex)?;
        Ok(json!(txid))
    }

    fn transaction_get(&self, args: &TxGetArgs) -> Result<Value> {
        let (txid, verbose) = args.into();
        let raw = self
            .daemon
            .raw_transaction(txid)?
            .ok_or_else(|| anyhow!("unknown transaction {}", txid))?;
        let tx_hex = hex::encode(&raw.bytes);
        if !verbose {
            return Ok(json!(tx_hex));
        }
        let height = raw.blockhash.and_then(|hash| self.tracker.height_of(&hash));
        let tip = self.tracker.tip().map(|(h, _)| h);
        let confirmations = match (height, tip) {
            (Some(h), Some(t)) if t >= h => t - h + 1,
            _ => 0,
        };
        Ok(json!({
            "txid": txid,
            "hex": tx_hex,
            "size": raw.bytes.len(),
            "blockhash": raw.blockhash,
            "height": height,
            "confirmations": confirmations,
        }))
    }

    fn block_hash_at(&self, height: usize) -> Result<BlockHash> {
        match self.tracker.headers().get(height) {
            None => bail!("missing block at {}", height),
            Some(header) => Ok(header.hash),
        }
    }

    fn transaction_get_merkle(&self, (txid, height): &(Txid, usize)) -> Result<Value> {
        let blockhash = self.block_hash_at(*height)?;
        let txids = self.daemon.block_txids(blockhash)?;
        match txids.iter().position(|current_txid| *current_txid == *txid) {
            None => bail!("missing txid {} in block {}", txid, blockhash),
            Some(position) => {
                let proof = Proof::create(&txids, position);
                Ok(json!({
                    "block_height": height,
                    "pos": proof.position(),
                    "merkle": proof.to_hex(),
                }))
            }
        }
    }

    fn transaction_from_pos(&self, args: &TxFromPosArgs) -> Result<Value> {
        let (height, tx_pos, merkle) = args.into();
        let blockhash = self.block_hash_at(height)?;
        let txids = self.daemon.block_txids(blockhash)?;
        if tx_pos >= txids.len() {
            bail!("invalid tx_pos {} in block at height {}", tx_pos, height);
        }
        let txid: Txid = txids[tx_pos];
        if merkle {
            let proof = Proof::create(&txids, tx_pos);
            Ok(json!({"tx_hash": txid, "merkle": proof.to_hex()}))
        } else {
            // The protocol specifies a bare transaction hash when `merkle` is false.
            Ok(json!(txid))
        }
    }

    fn get_fee_histogram(&self) -> Result<Value> {
        Ok(json!(self.tracker.fees_histogram()))
    }

    fn server_id(&self) -> String {
        format!("canary-electrs/{}", ELECTRS_VERSION)
    }

    fn version(&self, (client_id, client_version): &(String, VersionRequest)) -> Result<Value> {
        match client_version {
            VersionRequest::Single(exact) => check_between(PROTOCOL_VERSION, exact, exact),
            VersionRequest::MinMax(min, max) => check_between(PROTOCOL_VERSION, min, max),
        }
        .with_context(|| format!("unsupported request {:?} by {}", client_version, client_id))?;
        Ok(json!([self.server_id(), PROTOCOL_VERSION]))
    }

    fn features(&self) -> Result<Value> {
        let genesis = self.tracker.headers().first().map(|h| h.hash);
        Ok(json!({
            "genesis_hash": genesis,
            "hosts": {
                self.addr.ip().to_string(): {
                    "tcp_port": self.addr.port()
                }
            },
            "protocol_max": PROTOCOL_VERSION,
            "protocol_min": PROTOCOL_VERSION,
            "pruning": null,
            "server_version": self.server_id(),
            "hash_function": "sha256",
            "coin": "canary",
            "address_prefix": self.hrp,
            "scripthash": "sha256 of the lowercase address text",
            "merkle": "sha3 'canary-merkle-v1' over left||right; odd levels padded with the zero hash",
        }))
    }

    pub fn handle_requests(&self, client: &mut Client, lines: &[String]) -> Vec<String> {
        lines
            .iter()
            .map(|line| {
                parse_requests(line)
                    .map(Calls::parse)
                    .map_err(error_msg_no_id)
            })
            .map(|calls| self.handle_calls(client, calls).to_string())
            .collect()
    }

    fn handle_calls(&self, client: &mut Client, calls: Result<Calls, Value>) -> Value {
        let calls: Calls = match calls {
            Ok(calls) => calls,
            Err(response) => return response, // JSON parsing failed - the response does not contain request id
        };

        match calls {
            Calls::Batch(batch) => {
                if let Some(result) = self.try_multi_call(client, &batch) {
                    return json!(result);
                }
                json!(batch
                    .into_iter()
                    .map(|result| self.single_call(client, result))
                    .collect::<Vec<Value>>())
            }
            Calls::Single(result) => self.single_call(client, result),
        }
    }

    fn try_multi_call(
        &self,
        client: &mut Client,
        calls: &[Result<Call, Value>],
    ) -> Option<Vec<Value>> {
        // exit if any call failed to parse
        let valid_calls = calls
            .iter()
            .map(|result| result.as_ref().ok())
            .collect::<Option<Vec<&Call>>>()?;

        // only "blockchain.scripthashes.subscribe" are supported
        let scripthashes: Vec<ScriptHash> = valid_calls
            .iter()
            .map(|call| match &call.params {
                Params::ScriptHashSubscribe((scripthash,)) => Some(*scripthash),
                _ => None, // exit if any of the calls is not supported
            })
            .collect::<Option<Vec<ScriptHash>>>()?;

        Some(
            self.rpc_duration
                .observe_duration("blockchain.scripthash.subscribe:multi", || {
                    self.scripthashes_subscribe(client, &scripthashes)
                        .zip(valid_calls)
                        .map(|(result, call)| call.response(result))
                        .collect::<Vec<Value>>()
                }),
        )
    }

    fn single_call(&self, client: &mut Client, call: Result<Call, Value>) -> Value {
        let call = match call {
            Ok(call) => call,
            Err(response) => return response, // params parsing may fail - the response contains request id
        };
        self.rpc_duration.observe_duration(&call.method, || {
            let result = match &call.params {
                Params::Banner => Ok(json!(self.banner)),
                Params::BlockHeader(args) => self.block_header(*args),
                Params::BlockHeaders(args) => self.block_headers(*args),
                Params::Donation => Ok(Value::Null),
                Params::EstimateFee(args) => self.estimate_fee(*args),
                Params::Features => self.features(),
                Params::HeadersSubscribe => self.headers_subscribe(client),
                Params::MempoolFeeHistogram => self.get_fee_histogram(),
                Params::PeersSubscribe => Ok(json!([])),
                Params::Ping => Ok(Value::Null),
                Params::RelayFee => self.relayfee(),
                Params::ScriptHashGetBalance((sh,)) => self.scripthash_get_balance(client, sh),
                Params::ScriptHashGetHistory((sh,)) => self.scripthash_get_history(client, sh),
                Params::ScriptHashListUnspent((sh,)) => self.scripthash_list_unspent(client, sh),
                Params::ScriptHashSubscribe((sh,)) => self.scripthash_subscribe(client, sh),
                Params::ScriptHashUnsubscribe((sh,)) => self.scripthash_unsubscribe(client, sh),
                Params::AddressGetBalance((a,)) => self
                    .address_scripthash(a)
                    .and_then(|sh| self.scripthash_get_balance(client, &sh)),
                Params::AddressGetHistory((a,)) => self
                    .address_scripthash(a)
                    .and_then(|sh| self.scripthash_get_history(client, &sh)),
                Params::AddressListUnspent((a,)) => self
                    .address_scripthash(a)
                    .and_then(|sh| self.scripthash_list_unspent(client, &sh)),
                Params::AddressSubscribe((a,)) => self
                    .address_scripthash(a)
                    .and_then(|sh| self.scripthash_subscribe(client, &sh)),
                Params::AddressScriptHash((a,)) => self.address_scripthash(a).map(|sh| json!(sh)),
                Params::TransactionBroadcast(args) => self.transaction_broadcast(args),
                Params::TransactionGet(args) => self.transaction_get(args),
                Params::TransactionGetMerkle(args) => self.transaction_get_merkle(args),
                Params::TransactionFromPosition(args) => self.transaction_from_pos(args),
                Params::Version(args) => self.version(args),
                Params::Canary(method, params) => crate::explorer::Explorer {
                    tracker: &self.tracker,
                    daemon: &self.daemon,
                    hrp: self.hrp,
                }
                .handle(method, params),
            };
            call.response(result)
        })
    }
}

/// Feathers per byte -> CANARY per kB.
fn per_kb(feathers_per_byte: u64) -> f64 {
    (feathers_per_byte * 1000) as f64 / canary_primitives::FEATHERS_PER_CANARY as f64
}

#[derive(Deserialize)]
enum Params {
    Banner,
    BlockHeader((usize,)),
    BlockHeaders((usize, usize)),
    TransactionBroadcast((String,)),
    Donation,
    EstimateFee((u16,)),
    Features,
    HeadersSubscribe,
    MempoolFeeHistogram,
    PeersSubscribe,
    Ping,
    RelayFee,
    ScriptHashGetBalance((ScriptHash,)),
    ScriptHashGetHistory((ScriptHash,)),
    ScriptHashListUnspent((ScriptHash,)),
    ScriptHashSubscribe((ScriptHash,)),
    ScriptHashUnsubscribe((ScriptHash,)),
    AddressGetBalance((String,)),
    AddressGetHistory((String,)),
    AddressListUnspent((String,)),
    AddressSubscribe((String,)),
    AddressScriptHash((String,)),
    TransactionGet(TxGetArgs),
    TransactionGetMerkle((Txid, usize)),
    TransactionFromPosition(TxFromPosArgs),
    Version((String, VersionRequest)),
    /// Read-only explorer methods, see explorer.rs.
    Canary(String, Value),
}

impl Params {
    fn parse(method: &str, params: Value) -> std::result::Result<Params, StandardError> {
        Ok(match method {
            "blockchain.block.header" => Params::BlockHeader(convert(params)?),
            "blockchain.block.headers" => Params::BlockHeaders(convert(params)?),
            "blockchain.estimatefee" => Params::EstimateFee(convert(params)?),
            "blockchain.headers.subscribe" => Params::HeadersSubscribe,
            "blockchain.relayfee" => Params::RelayFee,
            "blockchain.scripthash.get_balance" => Params::ScriptHashGetBalance(convert(params)?),
            "blockchain.scripthash.get_history" => Params::ScriptHashGetHistory(convert(params)?),
            "blockchain.scripthash.listunspent" => Params::ScriptHashListUnspent(convert(params)?),
            "blockchain.scripthash.subscribe" => Params::ScriptHashSubscribe(convert(params)?),
            "blockchain.scripthash.unsubscribe" => Params::ScriptHashUnsubscribe(convert(params)?),
            "blockchain.address.get_balance" => Params::AddressGetBalance(convert(params)?),
            "blockchain.address.get_history" => Params::AddressGetHistory(convert(params)?),
            "blockchain.address.listunspent" => Params::AddressListUnspent(convert(params)?),
            "blockchain.address.subscribe" => Params::AddressSubscribe(convert(params)?),
            "blockchain.address.get_scripthash" => Params::AddressScriptHash(convert(params)?),
            "blockchain.transaction.broadcast" => Params::TransactionBroadcast(convert(params)?),
            "blockchain.transaction.get" => Params::TransactionGet(convert(params)?),
            "blockchain.transaction.get_merkle" => Params::TransactionGetMerkle(convert(params)?),
            "blockchain.transaction.id_from_pos" => {
                Params::TransactionFromPosition(convert(params)?)
            }
            "mempool.get_fee_histogram" => Params::MempoolFeeHistogram,
            "server.banner" => Params::Banner,
            "server.donation_address" => Params::Donation,
            "server.features" => Params::Features,
            "server.peers.subscribe" => Params::PeersSubscribe,
            "server.ping" => Params::Ping,
            "server.version" => Params::Version(convert(params)?),
            m if m.starts_with("canary.") => Params::Canary(m.to_string(), params),
            _ => {
                warn!("unknown method {}", method);
                return Err(StandardError::MethodNotFound);
            }
        })
    }
}

struct Call {
    id: Value,
    method: String,
    params: Params,
}

impl Call {
    fn parse(request: Request) -> Result<Call, Value> {
        match Params::parse(&request.method, request.params) {
            Ok(params) => Ok(Call {
                id: request.id,
                method: request.method,
                params,
            }),
            Err(e) => Err(error_msg(&request.id, RpcError::Standard(e))),
        }
    }

    fn response(&self, result: Result<Value>) -> Value {
        match result {
            Ok(value) => result_msg(&self.id, value),
            Err(err) => {
                warn!("RPC {} failed: {:#}", self.method, err);
                match node_error(&err) {
                    Some(e) => error_msg(&self.id, RpcError::DaemonError(e.clone())),
                    None => error_msg(&self.id, RpcError::BadRequest(err)),
                }
            }
        }
    }
}

enum Calls {
    Batch(Vec<Result<Call, Value>>),
    Single(Result<Call, Value>),
}

impl Calls {
    fn parse(requests: Requests) -> Calls {
        match requests {
            Requests::Single(request) => Calls::Single(Call::parse(request)),
            Requests::Batch(batch) => {
                Calls::Batch(batch.into_iter().map(Call::parse).collect::<Vec<_>>())
            }
        }
    }
}

fn convert<T>(params: Value) -> std::result::Result<T, StandardError>
where
    T: serde::de::DeserializeOwned,
{
    let params_str = params.to_string();
    serde_json::from_value(params).map_err(|err| {
        warn!("invalid params {}: {}", params_str, err);
        StandardError::InvalidParams
    })
}

fn notification(method: &str, params: &[Value]) -> Value {
    json!({"jsonrpc": "2.0", "method": method, "params": params})
}

fn result_msg(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error_msg(id: &Value, error: RpcError) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": error.to_value()})
}

fn error_msg_no_id(err: StandardError) -> Value {
    error_msg(&Value::Null, RpcError::Standard(err))
}

fn parse_requests(line: &str) -> Result<Requests, StandardError> {
    match serde_json::from_str(line) {
        // parse JSON from str
        Ok(value) => match serde_json::from_value(value) {
            // parse RPC from JSON
            Ok(requests) => Ok(requests),
            Err(err) => {
                warn!("invalid RPC request ({:?}): {}", line, err);
                Err(StandardError::InvalidRequest)
            }
        },
        Err(err) => {
            warn!("invalid JSON ({:?}): {}", line, err);
            Err(StandardError::ParseError)
        }
    }
}

fn parse_version(version: &str) -> Result<Version> {
    let result = version
        .split('.')
        .map(|part| usize::from_str(part).with_context(|| format!("invalid version {}", version)))
        .collect::<Result<Vec<usize>>>()?;
    Ok(Version(result))
}

#[derive(PartialOrd, PartialEq, Debug)]
struct Version(Vec<usize>);

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        for (i, v) in self.0.iter().enumerate() {
            if i > 0 {
                write!(f, ".")?;
            }
            write!(f, "{}", v)?;
        }
        Ok(())
    }
}

fn check_between(version_str: &str, min_str: &str, max_str: &str) -> Result<()> {
    let version = parse_version(version_str)?;
    let min = parse_version(min_str)?;
    if version < min {
        bail!("version {} < {}", version, min);
    }
    let max = parse_version(max_str)?;
    if version > max {
        bail!("version {} > {}", version, max);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version() {
        assert_eq!(parse_version("1").unwrap(), Version(vec![1]));
        assert_eq!(parse_version("1.2").unwrap(), Version(vec![1, 2]));
        assert_eq!(parse_version("1.2.345").unwrap(), Version(vec![1, 2, 345]));

        assert!(parse_version("1.2").unwrap() < parse_version("1.100").unwrap());
    }

    #[test]
    fn test_between() {
        assert!(check_between("1.4", "1.4", "1.4").is_ok());
        assert!(check_between("1.4", "1.4", "1.5").is_ok());
        assert!(check_between("1.4", "1.3", "1.4").is_ok());
        assert!(check_between("1.4", "1.3", "1.5").is_ok());

        assert!(check_between("1.4", "1.5", "1.5").is_err());
        assert!(check_between("1.4", "1.3", "1.3").is_err());
        assert!(check_between("1.4", "1.4.1", "1.5").is_err());
        assert!(check_between("1.4", "1", "1").is_err());
    }

    #[test]
    fn test_tx_from_pos_args() {
        // `merkle` is optional per the protocol, defaulting to false.
        let args: TxFromPosArgs = serde_json::from_str("[630000,68]").unwrap();
        assert_eq!(<(usize, usize, bool)>::from(&args), (630000, 68, false));

        let args: TxFromPosArgs = serde_json::from_str("[630000,68,false]").unwrap();
        assert_eq!(<(usize, usize, bool)>::from(&args), (630000, 68, false));

        let args: TxFromPosArgs = serde_json::from_str("[630000,68,true]").unwrap();
        assert_eq!(<(usize, usize, bool)>::from(&args), (630000, 68, true));

        // Malformed params are still rejected.
        assert!(serde_json::from_str::<TxFromPosArgs>("[630000]").is_err());
        assert!(serde_json::from_str::<TxFromPosArgs>("[]").is_err());
        assert!(serde_json::from_str::<TxFromPosArgs>("[630000,68,1]").is_err());
        assert!(serde_json::from_str::<TxFromPosArgs>("[630000,68,true,1]").is_err());
    }

    #[test]
    fn test_params_id_from_pos() {
        // Both arities are accepted by the method dispatcher.
        for params in ["[630000,68]", "[630000,68,true]"] {
            let parsed = Params::parse(
                "blockchain.transaction.id_from_pos",
                serde_json::from_str(params).unwrap(),
            );
            assert!(
                matches!(parsed, Ok(Params::TransactionFromPosition(_))),
                "failed to parse {params}"
            );
        }
    }

    #[test]
    fn test_requests() {
        assert!(matches!(
            parse_requests("foo"),
            Err(StandardError::ParseError)
        ));
        assert!(matches!(
            parse_requests(r"{}"),
            Err(StandardError::InvalidRequest)
        ));
        assert!(parse_requests(r#"{"id":1,"method":"name","params":[]}"#).is_ok());
        assert!(parse_requests(r#"{"id":1,"method":"name","params":[],"unrelated":42}"#).is_ok());
        assert!(parse_requests(r#" { "id" : 1 , "method" : "name" , "params" : [ ] } "#).is_ok());
    }
}
