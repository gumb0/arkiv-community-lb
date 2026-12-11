//! Boots the LB: bind both listeners, serve until shutdown. Built to run
//! in-process — tests bind port 0 and read the real addresses back, and
//! hand in a fake chain where the binary hands in the real clients.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};

use tokio::{net::TcpListener, sync::watch, task::JoinHandle};

use crate::{
    admin,
    chain::{ChainReader, ChainWriter, reader::Reader, writer::Writer},
    config::Config,
    forwarder::Forwarder,
    integrity::IntegrityChecker,
    marketplace::{
        admission::Agreements,
        agent::{self, Agent},
    },
    monitor, pool, proxy,
    relay_check::{InFlight, RelayChecker},
    sample_keys::SampleKeys,
    stats,
};

/// The agent reads pages of records, heavier than a probe's one number.
const AGENT_READ_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub struct Service {
    pub public_addr: SocketAddr,
    pub admin_addr: SocketAddr,
    pub pool: Arc<pool::Pool>,
    pub stats: Arc<Mutex<stats::Stats>>,
    /// The relay check's timed reads under way. Here for the tests
    /// only, which put a read in flight themselves.
    pub in_flight: Arc<InFlight>,
    shutdown: watch::Sender<bool>,
    tasks: Vec<JoinHandle<()>>,
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("cannot listen on {addr}")]
    Bind {
        addr: SocketAddr,
        #[source]
        source: std::io::Error,
    },
    #[error(transparent)]
    Provider(#[from] pool::InvalidUrl),
    #[error("{what} {url:?} does not parse")]
    Url {
        what: &'static str,
        url: String,
        #[source]
        source: url::ParseError,
    },
    #[error(
        "[marketplace] is configured but ARKIV_RPC_URL is not set: the agent reads offers and \
         its own records from the reference"
    )]
    MarketplaceNeedsReference,
    #[error(
        "[integrity] is configured but ARKIV_RPC_URL is not set: the rounds compare providers \
         against the reference"
    )]
    IntegrityNeedsReference,
    #[error("the marketplace agent could not start")]
    Marketplace(#[source] agent::StartError),
    #[error("health.chain_id is {configured}, but the sidecar writes to chain {actual}")]
    ChainMismatch { configured: u64, actual: u64 },
}

/// The service with the real chain clients, when the marketplace is
/// configured: the read client on the reference, the writer client on
/// the sidecar.
pub async fn start(config: Config) -> Result<Service, StartError> {
    let chain = match &config.marketplace {
        Some(marketplace) => {
            let reference_url = parse_url(
                "reference url",
                config
                    .reference
                    .as_deref()
                    .ok_or(StartError::MarketplaceNeedsReference)?,
            )?;
            let writer_url = parse_url("marketplace.writer_url", &marketplace.writer_url)?;
            // Its own client: the chain clients talk to the reference and the
            // sidecar, not to providers.
            let client = reqwest::Client::new();
            Some((
                Reader::new(
                    client.clone(),
                    reference_url,
                    config.reference_key.clone(),
                    AGENT_READ_TIMEOUT,
                ),
                Writer::new(client, writer_url),
            ))
        }
        None => None,
    };
    start_with(config, chain).await
}

fn parse_url(what: &'static str, url: &str) -> Result<reqwest::Url, StartError> {
    reqwest::Url::parse(url).map_err(|source| StartError::Url {
        what,
        url: url.to_owned(),
        source,
    })
}

/// The service over the given chain clients, which the marketplace
/// needs and a static-only configuration ignores. With the marketplace
/// configured, the chain is read before anything binds: a start that
/// cannot reach the reference or the sidecar touches no port.
pub async fn start_with<R: ChainReader + 'static, W: ChainWriter + 'static>(
    config: Config,
    chain: Option<(R, W)>,
) -> Result<Service, StartError> {
    // Refused before anything binds, like a provider URL that does not
    // parse.
    if config.integrity.is_some() && config.reference.is_none() {
        return Err(StartError::IntegrityNeedsReference);
    }
    let pool = Arc::new(pool::Pool::new(&config.providers)?);
    // One client for everything outbound to providers — forwards,
    // probes and integrity reads go to the same hosts, so they share
    // one connection pool.
    let client = reqwest::Client::builder()
        // A provider is not trusted to send the LB anywhere: a followed
        // 307 or 308 would repeat the client's POST to an address of
        // the provider's choosing, the writer sidecar on loopback
        // included. A redirect is a non-2xx answer, so it fails over.
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("the client builds");
    let ready = Arc::new(AtomicBool::new(false));
    // One page for both checks: the integrity check reads it, and the
    // relay check takes its keys from it.
    let sample_keys = Arc::new(SampleKeys::default());
    // One set of timed reads in flight for the relay check, which
    // fills it, and the Proxy, which looks its requests up in it.
    let in_flight = Arc::new(InFlight::default());
    let relay_checker = config.relay_check.as_ref().map(|relay_check| {
        Arc::new(RelayChecker::new(
            pool.clone(),
            client.clone(),
            sample_keys.clone(),
            in_flight.clone(),
            relay_check.clone(),
        ))
    });
    let checker = match (&config.integrity, &config.reference) {
        (Some(integrity), Some(url)) => {
            // Its own reader on the reference: a block read is heavier
            // than the probe's one number, so it gets the client's
            // timeout.
            let reference = Reader::new(
                client.clone(),
                parse_url("reference url", url)?,
                config.reference_key.clone(),
                config.proxy.attempt_timeout,
            );
            Some(Arc::new(IntegrityChecker::new(
                pool.clone(),
                client.clone(),
                reference,
                integrity.clone(),
                config.proxy.attempt_timeout,
                ready.clone(),
                sample_keys.clone(),
            )))
        }
        _ => {
            tracing::info!("no [integrity] section: providers are judged by probes alone");
            None
        }
    };
    let agent = if let Some(marketplace) = &config.marketplace {
        let (reader, writer) = chain.expect("the marketplace needs chain clients");
        let mut agent = Agent::start(reader, writer, marketplace.clone(), pool.clone())
            .await
            .map_err(StartError::Marketplace)?;
        if let Some(checker) = &checker {
            agent = agent.with_integrity(checker.clone());
        }
        if let Some(relay_checker) = &relay_checker {
            agent = agent.with_relay_check(relay_checker.clone());
        }
        let identity = agent.identity();
        if let Some(configured) = config.health.chain_id
            && configured != identity.chain_id
        {
            return Err(StartError::ChainMismatch {
                configured,
                actual: identity.chain_id,
            });
        }
        tracing::info!(
            address = %identity.address,
            chain = identity.chain_id,
            agreements = agent.agreements().len(),
            "marketplace agent started"
        );
        Some(Arc::new(agent))
    } else {
        None
    };

    let bind = |addr: SocketAddr| async move {
        TcpListener::bind(addr)
            .await
            .map_err(|source| StartError::Bind { addr, source })
    };
    let public = bind(config.listen.public).await?;
    let admin = bind(config.listen.admin).await?;
    let public_addr = public.local_addr().map_err(|source| StartError::Bind {
        addr: config.listen.public,
        source,
    })?;
    let admin_addr = admin.local_addr().map_err(|source| StartError::Bind {
        addr: config.listen.admin,
        source,
    })?;

    // One forwarder for both listeners: same client, same caps.
    let forwarder = Forwarder::new(client.clone(), &config.proxy);
    let state = Arc::new(proxy::ProxyState {
        pool: pool.clone(),
        forwarder: forwarder.clone(),
        config: config.proxy.clone(),
        flip_after: config.health.flip_after,
        in_flight: in_flight.clone(),
        relay_delay: config
            .relay_check
            .as_ref()
            .map_or(Duration::ZERO, |relay_check| relay_check.delay),
    });

    let stats = Arc::new(Mutex::new(stats::Stats::load(&config.stats.file)));
    let lb_address = agent
        .as_ref()
        .map(|agent| format!("{:#x}", agent.identity().address));

    let (shutdown, _) = watch::channel(false);
    let mut tasks = vec![
        serve(public, proxy::router(state), shutdown.subscribe()),
        serve(
            admin,
            admin::router(
                pool.clone(),
                ready.clone(),
                forwarder,
                &config.proxy,
                agent.clone().map(|agent| agent as Arc<dyn Agreements>),
                stats.clone(),
                lb_address,
            ),
            shutdown.subscribe(),
        ),
    ];
    if let Some(agent) = agent {
        tasks.push(tokio::spawn(agent.run(shutdown.subscribe())));
    }
    if let Some(checker) = checker {
        tasks.push(tokio::spawn(checker.run(shutdown.subscribe())));
    }
    if let Some(relay_checker) = relay_checker {
        tasks.push(tokio::spawn(relay_checker.run(shutdown.subscribe())));
    } else {
        tracing::info!("no [relay_check] section: no timed reads");
    }
    tasks.push(tokio::spawn(stats::run(
        stats.clone(),
        pool.clone(),
        config
            .stats
            .period
            .unwrap_or(Duration::from_secs(stats::HOUR)),
        config.stats.file.clone(),
        shutdown.subscribe(),
    )));
    if !config.health.disable_probing {
        let reference = match &config.reference {
            Some(url) => Some(Reader::new(
                client.clone(),
                parse_url("reference url", url)?,
                config.reference_key.clone(),
                config.health.probe_timeout,
            )),
            None => {
                tracing::warn!(
                    "no reference endpoint (ARKIV_RPC_URL): chain head lag goes unchecked"
                );
                None
            }
        };
        if config.health.chain_id.is_none() {
            tracing::warn!("health.chain_id is not set: chain identity goes unchecked");
        }
        let monitor = monitor::Monitor::new(
            pool.clone(),
            client,
            config.health.clone(),
            reference,
            ready,
        );
        tasks.push(tokio::spawn(monitor.run(shutdown.subscribe())));
    }

    Ok(Service {
        public_addr,
        admin_addr,
        pool,
        stats,
        in_flight,
        shutdown,
        tasks,
    })
}

/// Resolves when the process is asked to stop: Ctrl-C, or SIGTERM —
/// what `docker stop` sends.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if let Err(error) = tokio::signal::ctrl_c().await {
            tracing::error!(%error, "cannot wait for ctrl-c");
        }
    };
    let terminate = async {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(error) => tracing::error!(%error, "cannot wait for SIGTERM"),
        }
    };

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

fn serve(
    listener: TcpListener,
    router: axum::Router,
    mut shutdown: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let result = axum::serve(listener, router)
            .with_graceful_shutdown(async move {
                let _ = shutdown.changed().await;
            })
            .await;
        if let Err(error) = result {
            tracing::error!(%error, "listener exited with an error");
        }
    })
}

impl Service {
    /// Stops every task — listeners and Monitor — and waits them out.
    pub async fn shutdown(self) {
        let _ = self.shutdown.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
    }
}
