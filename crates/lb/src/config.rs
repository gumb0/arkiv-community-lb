//! Configuration: one `config.toml`, read once at startup — there is no
//! reload. The defaults below are the settled values; the committed
//! `config.example.toml` mirrors them, documents every field, and a test
//! keeps it parsing — field semantics are commented there.
//!
//! The reference endpoint is deliberately not here: the LB reads
//! `ARKIV_RPC_URL` / `ARKIV_API_KEY` from the environment — the same two
//! variables the chain-writer sidecar uses, so both components point at
//! the same endpoint and secrets never enter this file.

use std::{
    collections::HashSet,
    fs,
    net::{Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    time::Duration,
};

use alloy_primitives::U256;
use bytesize::ByteSize;
use serde::Deserialize;

use crate::chain::{reader::PAGE_LIMIT, records::Wei};

/// The longest lifetime the chain allows: 7,884,000 blocks of two
/// seconds, a value in the network's genesis. A create or extend past it
/// is refused at the chain.
const MAX_LIFETIME: Duration = Duration::from_secs(15_768_000);

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Config {
    pub listen: Listen,
    pub health: Health,
    pub proxy: Proxy,
    /// Absent: the LB runs on the static providers alone, with no
    /// discovery, no listing, no tunnel admission, and no Arkiv
    /// endpoint needed at startup.
    pub marketplace: Option<Marketplace>,
    /// Absent: no integrity rounds; a provider is judged by its probes
    /// alone. Present, it needs the reference endpoint too.
    pub integrity: Option<Integrity>,
    /// Absent: no timed reads, and no provider is judged a relay.
    /// Present, it needs `integrity` too.
    pub relay_check: Option<RelayCheck>,
    pub stats: Stats,
    pub providers: Vec<Provider>,
    /// The reference RPC endpoint. Comes from `ARKIV_RPC_URL` in the
    /// environment — the same variable the writer sidecar reads.
    #[serde(skip)]
    pub reference: Option<String>,
    /// Bearer token for the reference endpoint, from `ARKIV_API_KEY`;
    /// sent to the reference only, never to a provider.
    #[serde(skip)]
    pub reference_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Integrity {
    #[serde(with = "humantime_serde")]
    pub interval: Duration,
    #[serde(with = "humantime_serde")]
    pub confirm_after: Duration,
}

impl Default for Integrity {
    fn default() -> Self {
        Self {
            interval: Duration::from_secs(30 * 60),
            confirm_after: Duration::from_secs(30),
        }
    }
}

impl Integrity {
    fn validate(&self) -> Result<(), ConfigError> {
        for (name, duration) in [
            ("integrity.interval", self.interval),
            ("integrity.confirm_after", self.confirm_after),
        ] {
            if duration.is_zero() {
                return Err(ConfigError::Invalid(format!(
                    "{name} must be greater than zero"
                )));
            }
        }
        // The confirming re-ask happens inside the round that found the
        // mismatch; a wait as long as the interval would be a round of
        // its own.
        if self.confirm_after >= self.interval {
            return Err(ConfigError::Invalid(format!(
                "integrity.confirm_after ({:?}) must be shorter than interval ({:?}): a mismatch \
                 is asked again before the next round",
                self.confirm_after, self.interval
            )));
        }
        Ok(())
    }
}

/// How long a timed read may take. An answer this late or later counts
/// as slow, whatever the time; a longer wait would only hold the
/// connection longer.
pub const TIMED_READ_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RelayCheck {
    #[serde(with = "humantime_serde")]
    pub delay: Duration,
    #[serde(with = "humantime_serde")]
    pub interval: Duration,
    pub window: usize,
    #[serde(with = "humantime_serde")]
    pub admission_interval: Duration,
}

impl Default for RelayCheck {
    fn default() -> Self {
        Self {
            delay: Duration::from_millis(150),
            interval: Duration::from_secs(10 * 60),
            window: 6,
            admission_interval: Duration::from_secs(5),
        }
    }
}

impl RelayCheck {
    fn validate(&self) -> Result<(), ConfigError> {
        for (name, duration) in [
            ("relay_check.delay", self.delay),
            ("relay_check.interval", self.interval),
            ("relay_check.admission_interval", self.admission_interval),
        ] {
            if duration.is_zero() {
                return Err(ConfigError::Invalid(format!(
                    "{name} must be greater than zero"
                )));
            }
        }
        if self.window == 0 {
            return Err(ConfigError::Invalid(
                "relay_check.window must be at least 1".to_owned(),
            ));
        }
        if self.delay >= TIMED_READ_TIMEOUT {
            return Err(ConfigError::Invalid(format!(
                "relay_check.delay ({:?}) must be shorter than a timed read's timeout ({:?}): \
                 every answer would count as slow",
                self.delay, TIMED_READ_TIMEOUT
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Listen {
    pub public: SocketAddr,
    pub admin: SocketAddr,
}

impl Default for Listen {
    fn default() -> Self {
        Self {
            public: SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8545)), // 0.0.0.0:8545
            admin: SocketAddr::from((Ipv4Addr::LOCALHOST, 9545)),    // 127.0.0.1:9545
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Stats {
    pub file: PathBuf,
    /// Test hook, unreachable from the toml: the hour the stats are
    /// bucketed by, shortened so a test sees a bucket close.
    #[serde(skip)]
    pub period: Option<Duration>,
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            file: PathBuf::from("/var/lib/arkiv-lb/stats.json"),
            period: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Health {
    #[serde(with = "humantime_serde")]
    pub probe_interval: Duration,
    #[serde(with = "humantime_serde")]
    pub probe_timeout: Duration,
    pub flip_after: u32,
    #[serde(with = "humantime_serde")]
    pub max_probe_backoff: Duration,
    #[serde(with = "humantime_serde")]
    pub ref_height_interval: Duration,
    #[serde(with = "humantime_serde")]
    pub chainid_check_interval: Duration,
    pub chain_id: Option<u64>,
    pub lag_tolerance_blocks: u64,
    /// Test hook, unreachable from the toml: proxy tests set eligibility
    /// by hand and must not race a probe sweep.
    #[serde(skip)]
    pub disable_probing: bool,
}

impl Default for Health {
    fn default() -> Self {
        Self {
            probe_interval: Duration::from_secs(5),
            probe_timeout: Duration::from_secs(2),
            flip_after: 3,
            max_probe_backoff: Duration::from_secs(5 * 60),
            ref_height_interval: Duration::from_secs(60),
            chainid_check_interval: Duration::from_secs(5 * 60),
            chain_id: None,
            lag_tolerance_blocks: 30,
            disable_probing: false,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Proxy {
    #[serde(with = "humantime_serde")]
    pub attempt_timeout: Duration,
    #[serde(with = "humantime_serde")]
    pub request_timeout: Duration,
    pub max_retries: u32,
    pub max_request_size: ByteSize,
    pub max_response_size: ByteSize,
}

impl Default for Proxy {
    fn default() -> Self {
        Self {
            attempt_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(30),
            max_retries: 2,
            max_request_size: ByteSize::mib(2),
            max_response_size: ByteSize::mib(64),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub id: String,
    pub url: String,
}

/// The marketplace runs when this section is present. Two fields are a
/// deployment's own and have no default: the price and the tunnel
/// address. The section as a whole has no default either, so the field
/// defaults are given one by one.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Marketplace {
    #[serde(default = "default_writer_url")]
    pub writer_url: String,
    pub wei_per_call: Wei,
    /// This host's tunnel address, `host:port`.
    pub tunnel_server: String,
    #[serde(default = "default_max_providers")]
    pub max_providers: u32,
    /// The slots' tunnel ports start here, one per slot.
    #[serde(default = "default_remote_port_start")]
    pub remote_port_start: u16,
    #[serde(with = "humantime_serde", default = "default_discovery_interval")]
    pub discovery_interval: Duration,
    #[serde(with = "humantime_serde", default = "default_refresh_interval")]
    pub refresh_interval: Duration,
    #[serde(with = "humantime_serde", default = "default_agreement_life")]
    pub agreement_life: Duration,
    #[serde(with = "humantime_serde", default = "default_listing_life")]
    pub listing_life: Duration,
    #[serde(with = "humantime_serde", default = "default_counter_record_life")]
    pub counter_record_life: Duration,
    #[serde(with = "humantime_serde", default = "default_offer_max_lifetime")]
    pub offer_max_lifetime: Duration,
    #[serde(with = "humantime_serde", default = "default_settlement_period")]
    pub settlement_period: Duration,
    #[serde(with = "humantime_serde", default = "default_flush_interval")]
    pub flush_interval: Duration,
    #[serde(default = "default_max_calls_per_period")]
    pub max_calls_per_period: u64,
    /// In the toml as GLM, held as wei.
    #[serde(
        deserialize_with = "deserialize_glm",
        default = "default_gas_warn_below"
    )]
    pub gas_warn_below: Wei,
}

fn default_writer_url() -> String {
    "http://127.0.0.1:8560/".to_owned()
}
fn default_max_providers() -> u32 {
    90
}
fn default_remote_port_start() -> u16 {
    20000
}
fn default_discovery_interval() -> Duration {
    Duration::from_secs(5 * 60)
}
fn default_refresh_interval() -> Duration {
    Duration::from_secs(60 * 60)
}
fn default_agreement_life() -> Duration {
    Duration::from_secs(3 * 24 * 60 * 60)
}
fn default_listing_life() -> Duration {
    Duration::from_secs(30 * 24 * 60 * 60)
}
fn default_counter_record_life() -> Duration {
    Duration::from_secs(180 * 24 * 60 * 60)
}
fn default_offer_max_lifetime() -> Duration {
    Duration::from_secs(24 * 60 * 60)
}
fn default_settlement_period() -> Duration {
    Duration::from_secs(7 * 24 * 60 * 60)
}
fn default_flush_interval() -> Duration {
    Duration::from_secs(24 * 60 * 60)
}
fn default_max_calls_per_period() -> u64 {
    10_000_000
}
fn default_gas_warn_below() -> Wei {
    glm("0.1").expect("the default parses")
}

impl Marketplace {
    /// One port per slot, from the start port up.
    pub fn remote_ports(&self) -> impl Iterator<Item = u16> {
        (self.remote_port_start..=u16::MAX).take(self.max_providers as usize)
    }
}

/// A GLM amount written the human way, "0.02", to wei: eighteen
/// decimals, no exponent, no sign.
fn glm(text: &str) -> Result<Wei, String> {
    const DECIMALS: usize = 18;
    let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
    if whole.is_empty()
        || fraction.len() > DECIMALS
        || !whole
            .chars()
            .chain(fraction.chars())
            .all(|c| c.is_ascii_digit())
    {
        return Err(format!(
            "{text:?} is not a GLM amount: digits with at most {DECIMALS} decimals"
        ));
    }
    let digits = format!("{whole}{fraction:0<DECIMALS$}");
    U256::from_str_radix(&digits, 10)
        .map(Wei)
        .map_err(|_| format!("{text:?} is too large"))
}

fn deserialize_glm<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Wei, D::Error> {
    let text = String::deserialize(deserializer)?;
    glm(&text).map_err(serde::de::Error::custom)
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {path}")]
    Read {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} does not parse")]
    Parse {
        path: String,
        #[source]
        source: Box<toml::de::Error>,
    },
    #[error("{0}")]
    Invalid(String),
}

impl Config {
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        Self::parse(&text, &path.display().to_string())
    }

    fn parse(text: &str, path: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(text).map_err(|source| ConfigError::Parse {
            path: path.to_string(),
            source: Box::new(source),
        })?;
        config.validate()?;
        Ok(config)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        for (name, duration) in [
            ("health.probe_interval", self.health.probe_interval),
            ("health.probe_timeout", self.health.probe_timeout),
            ("proxy.attempt_timeout", self.proxy.attempt_timeout),
            ("proxy.request_timeout", self.proxy.request_timeout),
        ] {
            if duration.is_zero() {
                return Err(ConfigError::Invalid(format!(
                    "{name} must be greater than zero"
                )));
            }
        }
        for (name, size) in [
            ("proxy.max_request_size", self.proxy.max_request_size),
            ("proxy.max_response_size", self.proxy.max_response_size),
        ] {
            if size.as_u64() == 0 {
                return Err(ConfigError::Invalid(format!(
                    "{name} must be greater than zero"
                )));
            }
        }
        for (name, interval) in [
            ("ref_height_interval", self.health.ref_height_interval),
            ("chainid_check_interval", self.health.chainid_check_interval),
        ] {
            // These are only sampled at probe rounds: a value below
            // probe_interval silently behaves as "every sweep", which
            // is what zero already says.
            if !interval.is_zero() && interval < self.health.probe_interval {
                return Err(ConfigError::Invalid(format!(
                    "health.{name} is shorter than health.probe_interval: checks happen \
                     on probe rounds, so use 0 (every round) or at least the probe interval"
                )));
            }
        }
        if self.health.flip_after < 2 {
            return Err(ConfigError::Invalid(format!(
                "health.flip_after is {}, minimum is 2: a provider's health may \
                 only change after at least two results in a row agree",
                self.health.flip_after
            )));
        }
        let mut seen = HashSet::new();
        for provider in &self.providers {
            let id = &provider.id;
            if id.is_empty()
                || !id
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            {
                return Err(ConfigError::Invalid(format!(
                    "provider id {id:?} is not a valid handle (lowercase letters, digits, '-')"
                )));
            }
            if !seen.insert(id) {
                return Err(ConfigError::Invalid(format!(
                    "provider id {id:?} appears twice"
                )));
            }
            validate_http_url(&format!("provider {id:?}: url"), &provider.url)?;
        }
        if let Some(marketplace) = &self.marketplace {
            marketplace.validate()?;
        }
        if let Some(integrity) = &self.integrity {
            integrity.validate()?;
        }
        if let Some(relay_check) = &self.relay_check {
            relay_check.validate()?;
            if self.integrity.is_none() {
                return Err(ConfigError::Invalid(
                    "[relay_check] needs [integrity]: the relay check times answers and does not \
                     read them, so only the integrity check catches a provider that answers \
                     without the data"
                        .to_owned(),
                ));
            }
        }
        Ok(())
    }
}

fn validate_http_url(what: &str, url: &str) -> Result<(), ConfigError> {
    match reqwest::Url::parse(url) {
        Err(error) => Err(ConfigError::Invalid(format!(
            "{what} {url:?} does not parse: {error}"
        ))),
        Ok(parsed) if parsed.scheme() != "http" && parsed.scheme() != "https" => Err(
            ConfigError::Invalid(format!("{what} {url:?} is not http(s)")),
        ),
        Ok(_) => Ok(()),
    }
}

impl Marketplace {
    fn validate(&self) -> Result<(), ConfigError> {
        validate_http_url("marketplace.writer_url", &self.writer_url)?;
        for (name, duration) in [
            ("discovery_interval", self.discovery_interval),
            ("refresh_interval", self.refresh_interval),
            ("agreement_life", self.agreement_life),
            ("listing_life", self.listing_life),
            ("counter_record_life", self.counter_record_life),
            ("offer_max_lifetime", self.offer_max_lifetime),
            ("settlement_period", self.settlement_period),
            ("flush_interval", self.flush_interval),
        ] {
            if duration.is_zero() {
                return Err(ConfigError::Invalid(format!(
                    "marketplace.{name} must be greater than zero"
                )));
            }
        }
        // A lifetime is sent to the sidecar in seconds and becomes
        // whole blocks at two seconds each; anything else is refused
        // at the write, better refused here.
        for (name, duration) in [
            ("agreement_life", self.agreement_life),
            ("listing_life", self.listing_life),
            ("counter_record_life", self.counter_record_life),
            ("offer_max_lifetime", self.offer_max_lifetime),
        ] {
            if duration.subsec_nanos() != 0 || duration.as_secs() % 2 != 0 {
                return Err(ConfigError::Invalid(format!(
                    "marketplace.{name} must be an even number of seconds: lifetimes \
                     are whole blocks of two seconds"
                )));
            }
            if duration > MAX_LIFETIME {
                return Err(ConfigError::Invalid(format!(
                    "marketplace.{name} ({duration:?}) must be at most {MAX_LIFETIME:?}, \
                     the longest lifetime the chain allows"
                )));
            }
        }
        // An agreement that expired while its offer is still alive
        // would be accepted again from that offer. An offer is only
        // accepted when it expires within `offer_max_lifetime`, so a
        // refreshed agreement has to live longer than that. A newly
        // accepted record lives `offer_max_lifetime` too, and is told
        // from a refreshed one by that shorter life.
        if self.offer_max_lifetime >= self.agreement_life {
            return Err(ConfigError::Invalid(format!(
                "marketplace.offer_max_lifetime ({:?}) must be shorter than agreement_life \
                 ({:?}): an agreement has to outlive the offer it answers, or the offer is \
                 accepted again when the agreement expires",
                self.offer_max_lifetime, self.agreement_life
            )));
        }
        // The refresh leaves out records memory shows expired, and
        // memory learns a refreshed expiry at the next discovery poll:
        // the poll has to come before the next refresh.
        if self.discovery_interval >= self.refresh_interval {
            return Err(ConfigError::Invalid(format!(
                "marketplace.discovery_interval ({:?}) must be shorter than refresh_interval \
                 ({:?}): the poll after a refresh is what tells the next refresh which records \
                 still live",
                self.discovery_interval, self.refresh_interval
            )));
        }
        // A refresh sets a record's life anew, and the next refresh has
        // to come before that life runs out.
        for (name, life) in [
            ("agreement_life", self.agreement_life),
            ("listing_life", self.listing_life),
        ] {
            if life <= self.refresh_interval {
                return Err(ConfigError::Invalid(format!(
                    "marketplace.{name} ({life:?}) must be longer than refresh_interval ({:?}): \
                     a record refreshed to this life expires before the next refresh",
                    self.refresh_interval
                )));
            }
        }
        // The chain refuses an extend that does not move an expiry
        // later, which two refreshes landing in one block would ask for.
        if self.refresh_interval < Duration::from_secs(2) {
            return Err(ConfigError::Invalid(format!(
                "marketplace.refresh_interval ({:?}) must be at least two seconds, one block: \
                 two refreshes in one block ask for the same expiry, which is refused",
                self.refresh_interval
            )));
        }
        // A flush less often than the agreements live could lose a
        // whole agreement's count.
        if self.flush_interval > self.agreement_life {
            return Err(ConfigError::Invalid(format!(
                "marketplace.flush_interval ({:?}) must be at most agreement_life ({:?}): \
                 an agreement's count must reach the chain before the agreement can end",
                self.flush_interval, self.agreement_life
            )));
        }
        if self.max_calls_per_period == 0 {
            return Err(ConfigError::Invalid(
                "marketplace.max_calls_per_period must be at least 1: zero pays for nothing, \
                 it does not turn the cap off"
                    .to_owned(),
            ));
        }
        if u64::from(self.max_providers) > PAGE_LIMIT {
            return Err(ConfigError::Invalid(format!(
                "marketplace.max_providers is {}, maximum is {PAGE_LIMIT}: the agreement \
                 records are reloaded in one page of {PAGE_LIMIT} at startup",
                self.max_providers
            )));
        }
        let last = u32::from(self.remote_port_start) + self.max_providers;
        if last > u32::from(u16::MAX) + 1 {
            return Err(ConfigError::Invalid(format!(
                "marketplace.remote_port_start {} plus max_providers {} runs past port 65535",
                self.remote_port_start, self.max_providers
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Config, ConfigError> {
        Config::parse(text, "test")
    }

    /// The error with its whole cause chain, the way the binary prints
    /// it: a parse error's detail sits in the source, not in Display.
    fn rendered(error: &ConfigError) -> String {
        let mut rendered = error.to_string();
        let mut source = std::error::Error::source(error);
        while let Some(cause) = source {
            rendered.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        rendered
    }

    #[test]
    fn empty_config_yields_the_settled_defaults() {
        let config = parse("").expect("empty config is valid");
        assert_eq!(config.health.probe_interval, Duration::from_secs(5));
        assert_eq!(config.health.flip_after, 3);
        assert_eq!(config.health.ref_height_interval, Duration::from_secs(60));
        assert_eq!(config.health.lag_tolerance_blocks, 30);
        assert_eq!(config.proxy.max_retries, 2);
        assert_eq!(config.proxy.max_response_size, ByteSize::mib(64));
        assert_eq!(config.listen.public.port(), 8545);
        assert!(config.providers.is_empty());
        assert!(config.marketplace.is_none(), "no section, no marketplace");
        assert!(
            config.integrity.is_none(),
            "no section, no integrity rounds"
        );
        assert!(config.relay_check.is_none(), "no section, no timed reads");
    }

    #[test]
    fn the_integrity_section_yields_the_settled_defaults() {
        let config = parse("[integrity]\n").expect("an empty section is valid");
        let integrity = config.integrity.expect("the section is there");
        assert_eq!(integrity.interval, Duration::from_secs(30 * 60));
        assert_eq!(integrity.confirm_after, Duration::from_secs(30));
    }

    #[test]
    fn an_unknown_integrity_key_is_an_error() {
        let error = parse("[integrity]\nconfirm_afte = \"30s\"\n").expect_err("must refuse");
        assert!(rendered(&error).contains("confirm_afte"), "{error}");
    }

    #[test]
    fn integrity_durations_must_be_positive() {
        for field in ["interval", "confirm_after"] {
            let error =
                parse(&format!("[integrity]\n{field} = \"0s\"\n")).expect_err("must refuse");
            assert!(error.to_string().contains(field), "{error}");
        }
    }

    #[test]
    fn a_confirmation_wait_as_long_as_the_interval_is_refused() {
        let error = parse("[integrity]\ninterval = \"30s\"\nconfirm_after = \"30s\"\n")
            .expect_err("must refuse");
        assert!(error.to_string().contains("confirm_after"), "{error}");
        assert!(
            error.to_string().contains("before the next round"),
            "{error}"
        );
    }

    #[test]
    fn the_example_integrity_section_is_the_defaults() {
        let config = parse(include_str!("../../../config.example.toml")).expect("example parses");
        assert_eq!(config.integrity, Some(Integrity::default()));
    }

    #[test]
    fn the_relay_check_section_yields_the_settled_defaults() {
        let config = parse("[integrity]\n[relay_check]\n").expect("an empty section is valid");
        let relay_check = config.relay_check.expect("the section is there");
        assert_eq!(relay_check.delay, Duration::from_millis(150));
        assert_eq!(relay_check.interval, Duration::from_secs(10 * 60));
        assert_eq!(relay_check.window, 6);
        assert_eq!(relay_check.admission_interval, Duration::from_secs(5));
    }

    #[test]
    fn a_relay_check_section_without_integrity_is_refused() {
        let error = parse("[relay_check]\n").expect_err("must refuse");
        assert!(error.to_string().contains("needs [integrity]"), "{error}");
    }

    #[test]
    fn an_unknown_relay_check_key_is_an_error() {
        let error =
            parse("[integrity]\n[relay_check]\ndelai = \"150ms\"\n").expect_err("must refuse");
        assert!(rendered(&error).contains("delai"), "{error}");
    }

    #[test]
    fn relay_check_durations_must_be_positive() {
        for field in ["delay", "interval", "admission_interval"] {
            let error = parse(&format!("[integrity]\n[relay_check]\n{field} = \"0s\"\n"))
                .expect_err("must refuse");
            assert!(error.to_string().contains(field), "{error}");
        }
    }

    #[test]
    fn an_empty_relay_check_window_is_refused() {
        let error = parse("[integrity]\n[relay_check]\nwindow = 0\n").expect_err("must refuse");
        assert!(error.to_string().contains("window"), "{error}");
    }

    #[test]
    fn a_delay_as_long_as_the_timeout_is_refused() {
        let error = parse("[integrity]\n[relay_check]\ndelay = \"2s\"\n").expect_err("must refuse");
        assert!(error.to_string().contains("timeout"), "{error}");
    }

    #[test]
    fn the_example_relay_check_section_is_the_defaults() {
        let config = parse(include_str!("../../../config.example.toml")).expect("example parses");
        assert_eq!(config.relay_check, Some(RelayCheck::default()));
    }

    /// The two lines a deployment must write; everything else in the
    /// section has a default.
    const MARKETPLACE: &str = "[marketplace]\nwei_per_call = \"1000000000000000\"\ntunnel_server = \"203.0.113.10:7000\"\n";

    #[test]
    fn the_marketplace_section_yields_the_settled_defaults() {
        let config = parse(MARKETPLACE).expect("valid");
        let marketplace = config.marketplace.expect("the section is present");
        assert_eq!(marketplace.writer_url, "http://127.0.0.1:8560/");
        assert_eq!(marketplace.wei_per_call, Wei::new(1_000_000_000_000_000));
        assert_eq!(marketplace.tunnel_server, "203.0.113.10:7000");
        assert_eq!(marketplace.max_providers, 90);
        assert!(marketplace.remote_ports().eq(20000..=20089));
        assert_eq!(marketplace.discovery_interval, Duration::from_secs(300));
        assert_eq!(marketplace.refresh_interval, Duration::from_secs(3600));
        assert_eq!(marketplace.agreement_life, Duration::from_secs(259_200));
        assert_eq!(marketplace.listing_life, Duration::from_secs(2_592_000));
        assert_eq!(
            marketplace.counter_record_life,
            Duration::from_secs(15_552_000)
        );
        assert_eq!(marketplace.offer_max_lifetime, Duration::from_secs(86_400));
        assert_eq!(
            marketplace.gas_warn_below,
            Wei::new(100_000_000_000_000_000)
        );
        assert_eq!(
            marketplace.settlement_period,
            Duration::from_secs(7 * 86_400)
        );
        assert_eq!(marketplace.flush_interval, Duration::from_secs(86_400));
        assert_eq!(marketplace.max_calls_per_period, 10_000_000);
    }

    #[test]
    fn a_marketplace_section_without_the_price_or_the_tunnel_is_refused() {
        for missing in ["wei_per_call", "tunnel_server"] {
            let text: String = MARKETPLACE
                .lines()
                .filter(|line| !line.starts_with(missing))
                .map(|line| format!("{line}\n"))
                .collect();
            let rendered = rendered(&parse(&text).expect_err("must refuse"));
            assert!(rendered.contains(missing), "{rendered}");
        }
    }

    #[test]
    fn the_marketplace_section_parses() {
        let config = parse(&format!(
            "{MARKETPLACE}writer_url = \"http://10.0.0.2:8560\"\n\
             max_providers = 10\nremote_port_start = 30000\n\
             discovery_interval = \"1m\"\nagreement_life = \"1d\"\n\
             offer_max_lifetime = \"12h\"\nlisting_life = \"7d\"\ngas_warn_below = \"1.5\"\n"
        ))
        .expect("valid");
        let marketplace = config.marketplace.expect("the section is present");
        assert_eq!(marketplace.writer_url, "http://10.0.0.2:8560");
        assert_eq!(marketplace.max_providers, 10);
        assert!(marketplace.remote_ports().eq(30000..=30009));
        assert_eq!(marketplace.discovery_interval, Duration::from_secs(60));
        assert_eq!(marketplace.offer_max_lifetime, Duration::from_secs(43_200));
        assert_eq!(marketplace.agreement_life, Duration::from_secs(86_400));
        assert_eq!(marketplace.listing_life, Duration::from_secs(604_800));
        assert_eq!(
            marketplace.gas_warn_below,
            Wei::new(1_500_000_000_000_000_000)
        );
    }

    #[test]
    fn glm_amounts_are_decimal_with_eighteen_places() {
        assert_eq!(glm("0.02").unwrap(), Wei::new(20_000_000_000_000_000));
        assert_eq!(glm("1").unwrap(), Wei::new(1_000_000_000_000_000_000));
        assert_eq!(glm("0.000000000000000001").unwrap(), Wei::new(1));
        assert_eq!(glm("0").unwrap(), Wei::new(0));
        for bad in [
            "0.0000000000000000001",
            ".5",
            "1e3",
            "-1",
            "0x10",
            "one",
            "",
        ] {
            assert!(glm(bad).is_err(), "{bad:?} must be refused");
        }
        let error =
            parse(&format!("{MARKETPLACE}gas_warn_below = \"1e3\"\n")).expect_err("must refuse");
        let rendered = rendered(&error);
        assert!(rendered.contains("gas_warn_below"), "{rendered}");
        assert!(rendered.contains("GLM amount"), "{rendered}");
    }

    #[test]
    fn marketplace_zero_durations_are_refused() {
        for name in [
            "discovery_interval",
            "refresh_interval",
            "agreement_life",
            "listing_life",
            "counter_record_life",
            "offer_max_lifetime",
            "settlement_period",
            "flush_interval",
        ] {
            let error = parse(&format!("{MARKETPLACE}{name} = \"0s\"\n")).expect_err("must refuse");
            assert!(error.to_string().contains(name), "{error}");
        }
    }

    #[test]
    fn a_lifetime_past_the_chains_maximum_is_refused() {
        for name in [
            "agreement_life",
            "listing_life",
            "counter_record_life",
            "offer_max_lifetime",
        ] {
            // One block more than the maximum.
            let error =
                parse(&format!("{MARKETPLACE}{name} = \"15768002s\"\n")).expect_err("must refuse");
            assert!(error.to_string().contains(name), "{error}");
            assert!(error.to_string().contains("longest lifetime"), "{error}");
        }
        parse(&format!(
            "{MARKETPLACE}counter_record_life = \"15768000s\"\n"
        ))
        .expect("exactly the maximum is fine");
        parse(&format!("{MARKETPLACE}listing_life = \"15768000s\"\n"))
            .expect("exactly the maximum is fine");
    }

    #[test]
    fn lifetimes_must_be_even_seconds() {
        for name in [
            "agreement_life",
            "listing_life",
            "counter_record_life",
            "offer_max_lifetime",
        ] {
            for odd in ["3s", "1m 1s", "2500ms"] {
                let error =
                    parse(&format!("{MARKETPLACE}{name} = \"{odd}\"\n")).expect_err("must refuse");
                assert!(error.to_string().contains(name), "{odd}: {error}");
                assert!(error.to_string().contains("even"), "{odd}: {error}");
            }
            // A four-second agreement life needs everything it is
            // checked against to fit it: a flush, a refresh that comes
            // sooner, a poll sooner than that, and an offer lifetime
            // shorter still.
            let rest: String = [
                ("flush_interval", "2s"),
                ("refresh_interval", "2s"),
                ("discovery_interval", "1s"),
                ("offer_max_lifetime", "2s"),
            ]
            .iter()
            .filter(|(key, _)| *key != name)
            .map(|(key, value)| format!("{key} = \"{value}\"\n"))
            .collect();
            parse(&format!("{MARKETPLACE}{name} = \"4s\"\n{rest}")).expect("even seconds are fine");
        }
        parse(&format!("{MARKETPLACE}discovery_interval = \"3s\"\n"))
            .expect("an interval is not a lifetime");
    }

    #[test]
    fn the_cap_fits_one_page() {
        let error = parse(&format!("{MARKETPLACE}max_providers = 101\n")).expect_err("must refuse");
        assert!(error.to_string().contains("max_providers"), "{error}");
        assert!(error.to_string().contains("one page"), "{error}");
        parse(&format!("{MARKETPLACE}max_providers = 100\n")).expect("a full page is fine");
        let config = parse(&format!("{MARKETPLACE}max_providers = 0\n"))
            .expect("a cap of zero accepts nobody");
        let marketplace = config.marketplace.expect("the section is present");
        assert_eq!(marketplace.remote_ports().count(), 0);
    }

    #[test]
    fn a_pay_cap_of_zero_is_refused() {
        let error =
            parse(&format!("{MARKETPLACE}max_calls_per_period = 0\n")).expect_err("must refuse");
        assert!(
            error.to_string().contains("max_calls_per_period"),
            "{error}"
        );
        parse(&format!("{MARKETPLACE}max_calls_per_period = 1\n")).expect("one is fine");
    }

    #[test]
    fn the_discovery_interval_is_shorter_than_the_refresh_interval() {
        let error = parse(&format!(
            "{MARKETPLACE}discovery_interval = \"1h\"\nrefresh_interval = \"1h\"\n"
        ))
        .expect_err("must refuse");
        assert!(error.to_string().contains("discovery_interval"), "{error}");
        assert!(error.to_string().contains("refresh_interval"), "{error}");
        parse(&format!(
            "{MARKETPLACE}discovery_interval = \"59m\"\nrefresh_interval = \"1h\"\n"
        ))
        .expect("shorter is fine");
    }

    #[test]
    fn a_refreshed_life_outlasts_the_refresh_interval() {
        for name in ["agreement_life", "listing_life"] {
            // The offer lifetime and the flush interval are set to fit
            // an agreement life this short, so neither is what refuses.
            let error = parse(&format!(
                "{MARKETPLACE}{name} = \"1h\"\nrefresh_interval = \"1h\"\n\
                 offer_max_lifetime = \"30m\"\nflush_interval = \"1h\"\n"
            ))
            .expect_err("must refuse");
            assert!(error.to_string().contains(name), "{error}");
            assert!(error.to_string().contains("refresh_interval"), "{error}");
            parse(&format!(
                "{MARKETPLACE}{name} = \"2h\"\nrefresh_interval = \"1h\"\n\
                 offer_max_lifetime = \"30m\"\nflush_interval = \"1h\"\n"
            ))
            .expect("longer is fine");
        }
    }

    #[test]
    fn the_refresh_interval_is_at_least_a_block() {
        let error = parse(&format!(
            "{MARKETPLACE}refresh_interval = \"1s\"\ndiscovery_interval = \"500ms\"\n"
        ))
        .expect_err("must refuse");
        assert!(error.to_string().contains("refresh_interval"), "{error}");
        assert!(error.to_string().contains("two seconds"), "{error}");
        parse(&format!(
            "{MARKETPLACE}refresh_interval = \"2s\"\ndiscovery_interval = \"1s\"\n"
        ))
        .expect("one block is fine");
    }

    #[test]
    fn an_agreement_outlives_the_offer_it_answers() {
        let error = parse(&format!(
            "{MARKETPLACE}offer_max_lifetime = \"2d\"\nagreement_life = \"2d\"\n"
        ))
        .expect_err("must refuse");
        assert!(error.to_string().contains("offer_max_lifetime"), "{error}");
        assert!(error.to_string().contains("agreement_life"), "{error}");
        parse(&format!(
            "{MARKETPLACE}offer_max_lifetime = \"1d\"\nagreement_life = \"2d\"\n"
        ))
        .expect("shorter is fine");
    }

    #[test]
    fn a_flush_fits_an_agreement() {
        let error =
            parse(&format!("{MARKETPLACE}flush_interval = \"4d\"\n")).expect_err("must refuse");
        assert!(error.to_string().contains("agreement_life"), "{error}");
        parse(&format!("{MARKETPLACE}flush_interval = \"3d\"\n"))
            .expect("as long as the agreement life is fine");
    }

    #[test]
    fn the_ports_stay_below_65536() {
        let error = parse(&format!(
            "{MARKETPLACE}max_providers = 3\nremote_port_start = 65534\n"
        ))
        .expect_err("must refuse");
        assert!(error.to_string().contains("remote_port_start"), "{error}");
        assert!(error.to_string().contains("65535"), "{error}");
        let config = parse(&format!(
            "{MARKETPLACE}max_providers = 3\nremote_port_start = 65533\n"
        ))
        .expect("ending on the last port is fine");
        let marketplace = config.marketplace.expect("the section is present");
        assert!(marketplace.remote_ports().eq(65533..=65535));
    }

    #[test]
    fn the_writer_url_must_be_http() {
        let error = parse(&format!(
            "{MARKETPLACE}writer_url = \"ws://127.0.0.1:8560\"\n"
        ))
        .expect_err("must refuse");
        assert!(error.to_string().contains("writer_url"), "{error}");
        let error =
            parse(&format!("{MARKETPLACE}writer_url = \"http://\"\n")).expect_err("must refuse");
        assert!(error.to_string().contains("does not parse"), "{error}");
    }

    #[test]
    fn chain_id_parses_and_defaults_to_unchecked() {
        assert_eq!(parse("").expect("valid").health.chain_id, None);
        let config = parse("[health]\nchain_id = 1337\n").expect("valid");
        assert_eq!(config.health.chain_id, Some(1337));
    }

    #[test]
    fn zero_durations_and_sizes_are_refused() {
        for (section, field) in [
            ("health", "probe_interval = \"0s\""),
            ("health", "probe_timeout = \"0s\""),
            ("proxy", "attempt_timeout = \"0s\""),
            ("proxy", "request_timeout = \"0s\""),
            ("proxy", "max_request_size = \"0B\""),
            ("proxy", "max_response_size = \"0B\""),
        ] {
            let error = parse(&format!("[{section}]\n{field}\n")).expect_err("must refuse");
            let name = field.split(' ').next().expect("field name");
            assert!(error.to_string().contains(name), "{error}");
        }
    }

    #[test]
    fn the_probing_test_hook_is_not_reachable_from_toml() {
        parse("[health]\ndisable_probing = true\n")
            .expect_err("a serde-skipped field must stay unknown to the toml");
    }

    #[test]
    fn the_stats_period_test_hook_is_not_reachable_from_toml() {
        parse("[stats]\nperiod = \"1s\"\n")
            .expect_err("a serde-skipped field must stay unknown to the toml");
    }

    #[test]
    fn zero_chainid_check_interval_means_every_round() {
        let config = parse("[health]\nchainid_check_interval = \"0s\"\n").expect("zero is legal");
        assert!(config.health.chainid_check_interval.is_zero());
    }

    #[test]
    fn check_intervals_below_the_probe_interval_are_refused() {
        for name in ["ref_height_interval", "chainid_check_interval"] {
            let error = parse(&format!("[health]\n{name} = \"1s\"\n")).expect_err("must refuse");
            assert!(error.to_string().contains(name), "{error}");
            parse(&format!("[health]\n{name} = \"5s\"\n"))
                .expect("equal to probe_interval is fine");
        }
    }

    #[test]
    fn the_reference_endpoint_is_not_reachable_from_toml() {
        parse("reference = \"http://example.org\"\n")
            .expect_err("the reference comes from the environment only");
    }

    #[test]
    fn the_reference_key_is_not_reachable_from_toml() {
        parse("reference_key = \"secret\"\n").expect_err("the key comes from the environment only");
    }

    #[test]
    fn flip_after_below_two_refuses_with_the_invariant_named() {
        let error = parse("[health]\nflip_after = 1\n").expect_err("must refuse");
        assert!(error.to_string().contains("flip_after"), "{error}");
        assert!(error.to_string().contains("in a row"), "{error}");
    }

    #[test]
    fn duplicate_provider_id_is_named() {
        let error = parse(
            "[[providers]]\nid = \"node-1\"\nurl = \"http://127.0.0.1:1\"\n\
             [[providers]]\nid = \"node-1\"\nurl = \"http://127.0.0.1:2\"\n",
        )
        .expect_err("must refuse");
        assert!(error.to_string().contains("node-1"), "{error}");
    }

    #[test]
    fn provider_id_charset_is_enforced() {
        let error = parse("[[providers]]\nid = \"Node_1\"\nurl = \"http://127.0.0.1:1\"\n")
            .expect_err("must refuse");
        assert!(error.to_string().contains("Node_1"), "{error}");
    }

    #[test]
    fn http_and_https_urls_are_accepted() {
        let config = parse(
            "[[providers]]\nid = \"node-1\"\nurl = \"http://127.0.0.1:18545\"\n\
             [[providers]]\nid = \"node-2\"\nurl = \"https://example.org\"\n",
        )
        .expect("http and https providers are valid");
        assert_eq!(config.providers.len(), 2);
    }

    #[test]
    fn non_http_schemes_are_refused() {
        for url in [
            "ftp://x",
            "ws://127.0.0.1:8546",
            "wss://example.org",
            "file:///etc/hosts",
            "unix:/var/run/node.sock",
        ] {
            let error = parse(&format!(
                "[[providers]]\nid = \"node-1\"\nurl = \"{url}\"\n"
            ))
            .expect_err("must refuse");
            assert!(error.to_string().contains("http"), "{url}: {error}");
        }
    }

    #[test]
    fn an_unparsable_url_is_refused_with_the_provider_named() {
        // "http://" passes a prefix check but is not a URL: no host.
        let error =
            parse("[[providers]]\nid = \"node-1\"\nurl = \"http://\"\n").expect_err("must refuse");
        assert!(error.to_string().contains("node-1"), "{error}");
        assert!(error.to_string().contains("does not parse"), "{error}");
    }

    #[test]
    fn unknown_keys_are_errors_not_silence() {
        let error = parse("[health]\nprobe_intreval = \"5s\"\n").expect_err("must refuse");
        let rendered = rendered(&error);
        assert!(rendered.contains("probe_intreval"), "{rendered}");
    }

    #[test]
    fn the_committed_example_parses_and_validates() {
        parse(include_str!("../../../config.example.toml")).expect("example must stay valid");
    }
}
