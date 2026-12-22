use anyhow::{Context, Result};

use crate::{
    config::Config,
    daemon::Daemon,
    index::{HeaderEntry, Index},
    mempool::{FeeHistogram, Mempool},
    metrics::Metrics,
    signals::{ExitError, ExitFlag},
    status::{Balance, ScriptHashStatus, UnspentEntry},
    types::BlockHash,
};

/// Electrum protocol subscriptions' tracker
pub struct Tracker {
    index: Index,
    mempool: Mempool,
    ignore_mempool: bool,
}

impl Tracker {
    pub fn new(config: &Config, metrics: Metrics, daemon: &Daemon) -> Result<Self> {
        let info = daemon.chain_info()?;
        let index = Index::open(&config.db_dir, config.network.hrp(), info.genesis)
            .context("failed to open index")?;
        Ok(Self {
            index,
            mempool: Mempool::new(&metrics),
            ignore_mempool: config.ignore_mempool,
        })
    }

    pub(crate) fn index(&self) -> &Index {
        &self.index
    }

    pub(crate) fn mempool(&self) -> &Mempool {
        &self.mempool
    }

    pub(crate) fn headers(&self) -> &[HeaderEntry] {
        self.index.headers()
    }

    pub(crate) fn tip(&self) -> Option<(u64, &HeaderEntry)> {
        let height = self.index.tip_height()?;
        Some((height, &self.index.headers()[height as usize]))
    }

    pub(crate) fn height_of(&self, hash: &BlockHash) -> Option<u64> {
        self.index.height_of(hash)
    }

    pub(crate) fn fees_histogram(&self) -> &FeeHistogram {
        self.mempool.fees_histogram()
    }

    pub(crate) fn get_unspent(&self, status: &ScriptHashStatus) -> Vec<UnspentEntry> {
        status.get_unspent()
    }

    pub(crate) fn sync(&mut self, daemon: &Daemon, exit_flag: &ExitFlag) -> Result<bool> {
        exit_flag.poll()?;
        let done = match self.index.sync(daemon, exit_flag) {
            Ok(done) => done,
            Err(e) if is_exit(&e) => return Err(e),
            Err(e) => {
                // The node restarting or busy is not fatal: serve what is indexed and retry.
                warn!("index sync failed, retrying: {:#}", e);
                return Ok(true);
            }
        };
        if done && !self.ignore_mempool {
            if let Err(e) = self.mempool.sync(daemon, &self.index) {
                warn!("mempool sync failed: {:#}", e);
            }
        }
        Ok(done)
    }

    pub(crate) fn update_scripthash_status(&self, status: &mut ScriptHashStatus) -> Result<bool> {
        let prev_statushash = status.statushash();
        status.sync(&self.index, &self.mempool)?;
        Ok(prev_statushash != status.statushash())
    }

    pub(crate) fn get_balance(&self, status: &ScriptHashStatus) -> Balance {
        status.get_balance()
    }
}

fn is_exit(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| cause.downcast_ref::<ExitError>().is_some())
}
