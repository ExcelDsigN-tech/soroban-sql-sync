use anyhow::{bail, Context, Result};
use axum::http::HeaderValue;
use std::net::SocketAddr;
use std::{env, ffi::OsString, fmt, path::PathBuf, time::Duration};

/// Ceiling we accept for the `/events` deadline. A value above this
/// would make the timeout meaningless, because the client's own TCP
/// read timeout would fire first.
const EVENTS_QUERY_TIMEOUT_MAX_MS: u64 = 10 * 60 * 1_000;

/// Default deadline for the `/events` queries. Conservative: longer
/// than any healthy request we have observed, short enough that a
/// client is not left waiting on a stuck one.
const EVENTS_QUERY_TIMEOUT_DEFAULT_MS: u64 = 30_000;

#[derive(Clone)]
pub struct Config {
    pub database_url: String,
    pub soroban_rpc_url: String,
    pub contract_ids: Vec<String>,
    pub api_addr: SocketAddr,
    pub galexie_dir: Option<PathBuf>,
    /// Browser origins allowed to read the API. Empty means no CORS headers.
    pub cors_allowed_origins: Vec<HeaderValue>,
    /// Deadline for the `/events` endpoint (#130), covering its count and
    /// page queries together. Once it elapses the handler stops waiting and
    /// returns 503 with `code: "timeout"`, so the client knows the request
    /// was deadline-cut rather than crashed. PostgreSQL is not told to cancel
    /// the statement: its pooled connection is reusable once that ends.
    pub events_query_timeout: Duration,
    pub poll_interval_ms: u64,
    pub rpc_batch_limit: usize,
    pub database_max_connections: u32,
}

// Hand-written so `{:?}` never prints the database URL (it holds the password)
// or the RPC URL (providers often put an API key in its path or query string).
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("database_url", &"<redacted>")
            .field("soroban_rpc_url", &"<redacted>")
            .field("contract_ids", &self.contract_ids)
            .field("api_addr", &self.api_addr)
            .field("galexie_dir", &self.galexie_dir)
            .field("cors_allowed_origins", &self.cors_allowed_origins)
            .field("events_query_timeout", &self.events_query_timeout)
            .field("poll_interval_ms", &self.poll_interval_ms)
            .field("rpc_batch_limit", &self.rpc_batch_limit)
            .field("database_max_connections", &self.database_max_connections)
            .finish()
    }
}

/// Returns only the host (and port) of a URL, dropping the scheme, any
/// credentials, the path and the query string, so it is safe to log.
pub fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority.rsplit('@').next().unwrap_or_default()
}

/// The settings `backfill` needs. It does not use the RPC endpoint, the API
/// address or the CORS origins, so it neither requires nor parses them.
#[derive(Clone)]
pub struct BackfillConfig {
    pub database_url: String,
    pub contract_ids: Vec<String>,
    pub galexie_dir: PathBuf,
    pub database_max_connections: u32,
}

// Hand-written so `{:?}` never prints the database URL.
impl fmt::Debug for BackfillConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackfillConfig")
            .field("database_url", &"<redacted>")
            .field("contract_ids", &self.contract_ids)
            .field("galexie_dir", &self.galexie_dir)
            .field("database_max_connections", &self.database_max_connections)
            .finish()
    }
}

impl BackfillConfig {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| env::var_os(key))
    }

    /// Reads `GALEXIE_DIR`, `DATABASE_URL` and `CONTRACT_IDS` (plus the optional
    /// pool size) from any source of variables.
    fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let var = |name: &str| lookup(name).and_then(|value| value.into_string().ok());

        let galexie_dir = lookup("GALEXIE_DIR")
            .map(PathBuf::from)
            .ok_or_else(|| anyhow::anyhow!("GALEXIE_DIR environment variable not set"))?;
        let database_url = var("DATABASE_URL")
            .ok_or_else(|| anyhow::anyhow!("DATABASE_URL environment variable not set"))?;
        let contract_ids = parse_contract_ids(var("CONTRACT_IDS"))?;
        let database_max_connections = parse_u32_var(
            "DATABASE_MAX_CONNECTIONS",
            var("DATABASE_MAX_CONNECTIONS").as_deref(),
            10,
            2,
            u32::MAX,
        )?;

        Ok(BackfillConfig {
            database_url,
            contract_ids,
            galexie_dir,
            database_max_connections,
        })
    }
}

/// Parses and validates `CONTRACT_IDS`; shared by the service and backfill.
fn parse_contract_ids(raw: Option<String>) -> Result<Vec<String>> {
    let contract_ids_str =
        raw.ok_or_else(|| anyhow::anyhow!("CONTRACT_IDS environment variable not set"))?;

    let contract_ids: Vec<String> = contract_ids_str
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();

    if contract_ids.is_empty() {
        bail!("CONTRACT_IDS must contain at least one contract ID");
    }
    for contract_id in &contract_ids {
        if !is_contract_strkey(contract_id) {
            bail!("CONTRACT_IDS contains an invalid contract ID: {contract_id}");
        }
    }
    Ok(contract_ids)
}

fn parse_events_query_timeout(raw: &str) -> Result<Duration> {
    let ms: u64 = raw.trim().parse().with_context(|| {
        format!(
            "EVENTS_QUERY_TIMEOUT_MS must be a non-negative integer in milliseconds, got {raw:?}"
        )
    })?;
    if ms == 0 {
        bail!("EVENTS_QUERY_TIMEOUT_MS must be greater than zero");
    }
    if ms > EVENTS_QUERY_TIMEOUT_MAX_MS {
        bail!(
            "EVENTS_QUERY_TIMEOUT_MS of {ms}ms exceeds the {EVENTS_QUERY_TIMEOUT_MAX_MS}ms ceiling"
        );
    }
    Ok(Duration::from_millis(ms))
}

impl Config {
    pub fn from_env() -> Result<Self> {
        Self::from_lookup(|key| env::var_os(key))
    }

    /// Builds the config from any source of variables, so tests need not touch the
    /// process environment (which tests running in parallel share).
    fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        // A value that is not valid Unicode counts as unset, as with `env::var`.
        let var = |name: &str| lookup(name).and_then(|value| value.into_string().ok());

        let database_url = var("DATABASE_URL")
            .ok_or_else(|| anyhow::anyhow!("DATABASE_URL environment variable not set"))?;

        let soroban_rpc_url = var("SOROBAN_RPC_URL")
            .ok_or_else(|| anyhow::anyhow!("SOROBAN_RPC_URL environment variable not set"))?;

        let contract_ids = parse_contract_ids(var("CONTRACT_IDS"))?;

        let api_addr = var("API_ADDR")
            .unwrap_or_else(|| "127.0.0.1:3000".to_string())
            .parse()
            .context("API_ADDR must be a valid socket address, e.g. 127.0.0.1:3000")?;
        let galexie_dir = lookup("GALEXIE_DIR").map(PathBuf::from);
        let cors_allowed_origins =
            parse_cors_origins(&var("CORS_ALLOWED_ORIGINS").unwrap_or_default())?;
        let events_query_timeout = match var("EVENTS_QUERY_TIMEOUT_MS") {
            Some(raw) => parse_events_query_timeout(&raw)?,
            None => Duration::from_millis(EVENTS_QUERY_TIMEOUT_DEFAULT_MS),
        };
        let poll_interval_ms = parse_u64_var(
            "POLL_INTERVAL_MS",
            var("POLL_INTERVAL_MS").as_deref(),
            5_000,
            1,
            u64::MAX,
        )?;
        let rpc_batch_limit = parse_usize_var(
            "RPC_BATCH_LIMIT",
            var("RPC_BATCH_LIMIT").as_deref(),
            100,
            1,
            10_000,
        )?;
        let database_max_connections = parse_u32_var(
            "DATABASE_MAX_CONNECTIONS",
            var("DATABASE_MAX_CONNECTIONS").as_deref(),
            10,
            2,
            u32::MAX,
        )?;

        Ok(Config {
            database_url,
            soroban_rpc_url,
            contract_ids,
            api_addr,
            galexie_dir,
            cors_allowed_origins,
            events_query_timeout,
            poll_interval_ms,
            rpc_batch_limit,
            database_max_connections,
        })
    }
}

fn parse_u64_var(name: &str, raw: Option<&str>, default: u64, min: u64, max: u64) -> Result<u64> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(default);
    };
    let value: u64 = raw
        .parse()
        .with_context(|| format!("{name} must be an integer"))?;
    if value < min || value > max {
        bail!("{name} must be between {min} and {max}");
    }
    Ok(value)
}

fn parse_usize_var(
    name: &str,
    raw: Option<&str>,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize> {
    Ok(parse_u64_var(name, raw, default as u64, min as u64, max as u64)? as usize)
}

fn parse_u32_var(name: &str, raw: Option<&str>, default: u32, min: u32, max: u32) -> Result<u32> {
    Ok(parse_u64_var(
        name,
        raw,
        u64::from(default),
        u64::from(min),
        u64::from(max),
    )? as u32)
}

/// Stellar contract strkey: version byte 0x10 (`C...`), 32-byte payload, CRC16.
fn is_contract_strkey(value: &str) -> bool {
    if value.len() != 56 || !value.starts_with('C') {
        return false;
    }
    let Some(decoded) = decode_base32(value) else {
        return false;
    };
    if decoded.len() != 35 || decoded[0] != 0x10 {
        return false;
    }
    let checksum = u16::from_le_bytes([decoded[33], decoded[34]]);
    crc16_xmodem(&decoded[..33]) == checksum
}

fn decode_base32(value: &str) -> Option<Vec<u8>> {
    let mut bits: u32 = 0;
    let mut bit_count = 0;
    let mut out = Vec::with_capacity(35);
    for byte in value.bytes() {
        let digit = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'2'..=b'7' => byte - b'2' + 26,
            _ => return None,
        };
        bits = (bits << 5) | u32::from(digit);
        bit_count += 5;
        if bit_count >= 8 {
            bit_count -= 8;
            out.push((bits >> bit_count) as u8);
            bits &= (1 << bit_count) - 1;
        }
    }
    if bit_count > 0 && bits != 0 {
        return None;
    }
    Some(out)
}

fn crc16_xmodem(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for byte in data {
        crc ^= u16::from(*byte) << 8;
        for _ in 0..8 {
            if crc & 0x8000 != 0 {
                crc = (crc << 1) ^ 0x1021;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Parses a comma-separated list of origins. Browsers send an origin as exactly
/// `scheme://host[:port]`, so anything else could never match and is rejected
/// at start-up rather than silently blocking the client.
fn parse_cors_origins(list: &str) -> Result<Vec<HeaderValue>> {
    list.split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .map(|origin| {
            let origin = origin.to_ascii_lowercase();
            let host = origin
                .strip_prefix("https://")
                .or_else(|| origin.strip_prefix("http://"))
                .unwrap_or_default();
            if host.contains('@') {
                bail!(
                    "CORS_ALLOWED_ORIGINS: {origin:?} contains credentials; credentials are not allowed; \
                     use scheme://host[:port], e.g. http://localhost:5173"
                );
            }
            if host.is_empty() || host.contains(|c: char| c.is_whitespace() || "/?#@*".contains(c))
            {
                bail!(
                    "CORS_ALLOWED_ORIGINS: {origin:?} is not an origin; use scheme://host[:port] \
                     without a path, trailing slash or wildcard, e.g. http://localhost:5173"
                );
            }
            // #233: validate the port explicitly so a non-numeric host:port
            // fails with a clear message instead of an opaque HeaderValue error.
            // A bracketed IPv6 host without a port (`[::1]`) has no port to check.
            if let Some((_, port)) = host.rsplit_once(':').filter(|_| !host.ends_with(']')) {
                if port.parse::<u16>().is_err() {
                    bail!(
                        "CORS_ALLOWED_ORIGINS: {origin:?} has an invalid port; \
                         expected a number between 1 and 65535"
                    );
                }
            }
            HeaderValue::from_str(&origin)
                .with_context(|| format!("CORS_ALLOWED_ORIGINS: {origin:?} is not valid"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_from_lookup_parses_contract_ids_and_defaults_api_addr() {
        let pairs = [
            ("DATABASE_URL", "postgres://localhost/test"),
            ("SOROBAN_RPC_URL", "https://soroban-rpc.stellar.org"),
            (
                "CONTRACT_IDS",
                "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC,CADQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQP5KR",
            ),
        ];
        let cfg = Config::from_lookup(lookup(&pairs)).unwrap();
        assert_eq!(cfg.contract_ids.len(), 2);
        assert_eq!(cfg.api_addr.to_string(), "127.0.0.1:3000");
    }

    /// A lookup over fixed pairs, so these tests never read or write the real environment.
    fn lookup<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            pairs
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| OsString::from(*value))
        }
    }

    const REQUIRED: [(&str, &str); 3] = [
        ("DATABASE_URL", "postgres://localhost/test"),
        ("SOROBAN_RPC_URL", "https://rpc.example.org"),
        (
            "CONTRACT_IDS",
            "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC",
        ),
    ];

    fn without(missing: &str) -> Vec<(&'static str, &'static str)> {
        REQUIRED
            .iter()
            .copied()
            .filter(|(key, _)| *key != missing)
            .collect()
    }

    #[test]
    fn each_required_variable_is_reported_by_name_when_unset() {
        for name in ["DATABASE_URL", "SOROBAN_RPC_URL", "CONTRACT_IDS"] {
            let pairs = without(name);
            let err = Config::from_lookup(lookup(&pairs)).unwrap_err().to_string();
            assert_eq!(err, format!("{name} environment variable not set"));
        }
    }

    #[test]
    fn contract_ids_that_are_empty_after_trimming_are_rejected() {
        for ids in ["", " , ", ",,"] {
            let pairs = [
                ("DATABASE_URL", "postgres://localhost/test"),
                ("SOROBAN_RPC_URL", "https://rpc.example.org"),
                ("CONTRACT_IDS", ids),
            ];
            let err = Config::from_lookup(lookup(&pairs)).unwrap_err().to_string();
            assert_eq!(
                err, "CONTRACT_IDS must contain at least one contract ID",
                "{ids:?}"
            );
        }
    }

    #[test]
    fn contract_ids_are_trimmed_and_blank_entries_dropped() {
        let pairs = [
            ("DATABASE_URL", "postgres://localhost/test"),
            ("SOROBAN_RPC_URL", "https://rpc.example.org"),
            (
                "CONTRACT_IDS",
                " CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC , ,CADQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQP5KR,",
            ),
        ];
        let cfg = Config::from_lookup(lookup(&pairs)).unwrap();
        assert_eq!(
            cfg.contract_ids,
            [
                "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC",
                "CADQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQP5KR"
            ]
        );
    }

    #[test]
    fn invalid_contract_ids_are_rejected_with_the_bad_value() {
        for bad in [
            "CA123",
            "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
            "not-a-contract",
        ] {
            let pairs = [
                ("DATABASE_URL", "postgres://localhost/test"),
                ("SOROBAN_RPC_URL", "https://rpc.example.org"),
                ("CONTRACT_IDS", bad),
            ];
            let err = Config::from_lookup(lookup(&pairs)).unwrap_err().to_string();
            assert_eq!(
                err,
                format!("CONTRACT_IDS contains an invalid contract ID: {bad}"),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn valid_contract_strkeys_are_accepted() {
        let cfg = Config::from_lookup(lookup(&REQUIRED)).unwrap();
        assert_eq!(
            cfg.contract_ids,
            ["CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC"]
        );
    }

    #[test]
    fn an_api_addr_that_is_not_a_socket_address_is_rejected() {
        for bad in ["localhost", "3000", "127.0.0.1", "not an address", ""] {
            let mut pairs = REQUIRED.to_vec();
            pairs.push(("API_ADDR", bad));
            let err = Config::from_lookup(lookup(&pairs)).unwrap_err().to_string();
            assert_eq!(
                err, "API_ADDR must be a valid socket address, e.g. 127.0.0.1:3000",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn api_addr_defaults_to_localhost_3000_and_can_be_set() {
        let cfg = Config::from_lookup(lookup(&REQUIRED)).unwrap();
        assert_eq!(cfg.api_addr.to_string(), "127.0.0.1:3000");

        let mut pairs = REQUIRED.to_vec();
        pairs.push(("API_ADDR", "0.0.0.0:8080"));
        let cfg = Config::from_lookup(lookup(&pairs)).unwrap();
        assert_eq!(cfg.api_addr.to_string(), "0.0.0.0:8080");
    }

    #[test]
    fn debug_output_redacts_database_url() {
        let cfg = Config {
            database_url: "postgres://user:s3cret@localhost/db".to_string(),
            soroban_rpc_url: "https://rpc.example.org/v1/k3y-s3cret?token=t0ken".to_string(),
            contract_ids: vec!["CA123".to_string()],
            api_addr: "127.0.0.1:3000".parse().unwrap(),
            galexie_dir: None,
            cors_allowed_origins: vec![],
            events_query_timeout: Duration::from_millis(EVENTS_QUERY_TIMEOUT_DEFAULT_MS),
            poll_interval_ms: 5_000,
            rpc_batch_limit: 100,
            database_max_connections: 10,
        };
        let out = format!("{cfg:?}");
        assert!(!out.contains("s3cret"));
        assert!(!out.contains("k3y"));
        assert!(!out.contains("t0ken"));
        assert!(out.contains("<redacted>"));
    }

    #[test]
    fn url_host_drops_scheme_credentials_path_and_query() {
        assert_eq!(
            url_host("https://rpc.example.org/v1/k3y?token=t0ken"),
            "rpc.example.org"
        );
        assert_eq!(
            url_host("https://user:pw@rpc.example.org:8000/x"),
            "rpc.example.org:8000"
        );
        assert_eq!(url_host("rpc.example.org?key=1"), "rpc.example.org");
    }

    #[test]
    fn backfill_config_does_not_need_rpc_url_api_addr_or_cors() {
        let pairs = [
            ("DATABASE_URL", "postgres://localhost/test"),
            (
                "CONTRACT_IDS",
                "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC",
            ),
            ("GALEXIE_DIR", "/data/galexie"),
            ("API_ADDR", "not an address"),
            ("CORS_ALLOWED_ORIGINS", "*"),
        ];
        let cfg = BackfillConfig::from_lookup(lookup(&pairs)).unwrap();
        assert_eq!(cfg.galexie_dir, PathBuf::from("/data/galexie"));
        assert_eq!(cfg.contract_ids.len(), 1);
        assert_eq!(cfg.database_max_connections, 10);
        assert!(!format!("{cfg:?}").contains("postgres://"));
    }

    #[test]
    fn backfill_config_reports_each_missing_variable_by_name() {
        let full = [
            ("DATABASE_URL", "postgres://localhost/test"),
            (
                "CONTRACT_IDS",
                "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYSC",
            ),
            ("GALEXIE_DIR", "/data/galexie"),
        ];
        for name in ["GALEXIE_DIR", "DATABASE_URL", "CONTRACT_IDS"] {
            let pairs: Vec<_> = full.iter().copied().filter(|(k, _)| *k != name).collect();
            let err = BackfillConfig::from_lookup(lookup(&pairs))
                .unwrap_err()
                .to_string();
            assert_eq!(err, format!("{name} environment variable not set"));
        }
    }

    #[test]
    fn service_config_still_requires_soroban_rpc_url() {
        let pairs = without("SOROBAN_RPC_URL");
        let err = Config::from_lookup(lookup(&pairs)).unwrap_err().to_string();
        assert_eq!(err, "SOROBAN_RPC_URL environment variable not set");
    }

    #[test]
    fn events_query_timeout_defaults_and_overrides() {
        let cfg = Config::from_lookup(lookup(&REQUIRED)).unwrap();
        assert_eq!(
            cfg.events_query_timeout,
            Duration::from_millis(EVENTS_QUERY_TIMEOUT_DEFAULT_MS)
        );

        let mut pairs = REQUIRED.to_vec();
        pairs.push(("EVENTS_QUERY_TIMEOUT_MS", "5000"));
        let cfg = Config::from_lookup(lookup(&pairs)).unwrap();
        assert_eq!(cfg.events_query_timeout, Duration::from_millis(5000));
    }

    #[test]
    fn events_query_timeout_rejects_zero_negative_and_over_ceiling() {
        for (bad, expected_fragment) in [
            ("0", "greater than zero"),
            ("not a number", "non-negative integer"),
            ("-500", "non-negative integer"),
            ("99999999999", "ceiling"),
        ] {
            let mut pairs = REQUIRED.to_vec();
            pairs.push(("EVENTS_QUERY_TIMEOUT_MS", bad));
            let err = Config::from_lookup(lookup(&pairs)).unwrap_err().to_string();
            assert!(err.contains(expected_fragment), "{bad}: {err}");
        }
    }

    #[test]
    fn cors_origins_are_trimmed_and_default_to_none() {
        assert!(parse_cors_origins("").unwrap().is_empty());
        assert_eq!(
            parse_cors_origins(" http://localhost:5173, ,https://App.example.com").unwrap(),
            ["http://localhost:5173", "https://app.example.com"]
        );
    }

    #[test]
    fn cors_origins_that_could_never_match_are_rejected() {
        for bad in [
            "*",
            "https://*.example.com",
            "localhost:5173",
            "https://",
            "https://example.com/",
            "https://example.com/app",
        ] {
            let err = parse_cors_origins(bad).unwrap_err().to_string();
            assert!(err.contains("CORS_ALLOWED_ORIGINS"), "{bad}: {err}");
        }
    }

    #[test]
    fn cors_origins_reject_embedded_credentials() {
        for bad in [
            "http://user:pass@localhost:5173",
            "https://user@example.com",
        ] {
            let err = parse_cors_origins(bad).unwrap_err().to_string();
            assert!(err.contains("CORS_ALLOWED_ORIGINS"), "{bad}: {err}");
            assert!(err.contains("credentials"), "{bad}: {err}");
            assert!(err.contains("scheme://host[:port]"), "{bad}: {err}");
        }
    }

    #[test]
    fn poll_batch_and_pool_sizes_default_when_unset() {
        let cfg = Config::from_lookup(lookup(&REQUIRED)).unwrap();
        assert_eq!(cfg.poll_interval_ms, 5_000);
        assert_eq!(cfg.rpc_batch_limit, 100);
        assert_eq!(cfg.database_max_connections, 10);
    }

    #[test]
    fn poll_batch_and_pool_sizes_can_be_set() {
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("POLL_INTERVAL_MS", "1500"));
        pairs.push(("RPC_BATCH_LIMIT", "250"));
        pairs.push(("DATABASE_MAX_CONNECTIONS", "4"));
        let cfg = Config::from_lookup(lookup(&pairs)).unwrap();
        assert_eq!(cfg.poll_interval_ms, 1_500);
        assert_eq!(cfg.rpc_batch_limit, 250);
        assert_eq!(cfg.database_max_connections, 4);
    }

    #[test]
    fn invalid_poll_interval_is_rejected_by_name() {
        let mut pairs = REQUIRED.to_vec();
        pairs.push(("POLL_INTERVAL_MS", "0"));
        let err = Config::from_lookup(lookup(&pairs)).unwrap_err().to_string();
        assert!(err.contains("POLL_INTERVAL_MS"), "{err}");
    }

    #[test]
    fn invalid_rpc_batch_limit_is_rejected_by_name() {
        for bad in ["0", "10001", "nope"] {
            let mut pairs = REQUIRED.to_vec();
            pairs.push(("RPC_BATCH_LIMIT", bad));
            let err = Config::from_lookup(lookup(&pairs)).unwrap_err().to_string();
            assert!(err.contains("RPC_BATCH_LIMIT"), "{bad}: {err}");
        }
    }

    #[test]
    fn invalid_database_max_connections_is_rejected_by_name() {
        for bad in ["1", "0", "many"] {
            let mut pairs = REQUIRED.to_vec();
            pairs.push(("DATABASE_MAX_CONNECTIONS", bad));
            let err = Config::from_lookup(lookup(&pairs)).unwrap_err().to_string();
            assert!(err.contains("DATABASE_MAX_CONNECTIONS"), "{bad}: {err}");
        }
    }

    #[test]
    fn cors_origins_reject_non_numeric_ports() {
        assert!(parse_cors_origins("http://localhost:abc")
            .unwrap_err()
            .to_string()
            .contains("port"));
        assert!(parse_cors_origins("http://localhost:5173").is_ok());
        assert!(parse_cors_origins("http://[::1]").is_ok());
        assert!(parse_cors_origins("http://[::1]:5173").is_ok());
        assert!(parse_cors_origins("http://[::1]:abc").is_err());
    }

    /// Error message produced with `extra` overriding `REQUIRED` (`lookup`
    /// returns the first matching pair).
    fn config_error(extra: &[(&str, &str)]) -> String {
        let mut pairs: Vec<(&str, &str)> = extra.to_vec();
        pairs.extend_from_slice(&REQUIRED);
        Config::from_lookup(lookup(&pairs)).unwrap_err().to_string()
    }

    #[cfg(unix)]
    fn invalid_utf8() -> OsString {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(vec![0xff])
    }

    /// These two variables are only checked for presence and valid Unicode, so
    /// a non-Unicode value takes the same by-name error path as an unset value.
    #[cfg(unix)]
    #[test]
    fn non_unicode_database_url_and_soroban_rpc_url_are_rejected_by_name() {
        for name in ["DATABASE_URL", "SOROBAN_RPC_URL"] {
            let err = Config::from_lookup(|key| {
                if key == name {
                    return Some(invalid_utf8());
                }
                REQUIRED
                    .iter()
                    .find(|(k, _)| *k == key)
                    .map(|(_, value)| OsString::from(*value))
            })
            .unwrap_err()
            .to_string();
            assert_eq!(err, format!("{name} environment variable not set"));
            assert!(err.contains(name));
        }
    }

    #[test]
    fn invalid_contract_ids_are_rejected_by_name() {
        let valid = REQUIRED[2].1;
        let mixed = format!("{valid},CA123");
        for bad in [
            "",
            " ",
            " , ",
            ",,",
            "CA123",
            "not-a-contract",
            "GAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAWHF",
            "CDLZFC3SYJYDZT7K67VZ75HPJVIEUVNIXF47ZG2FB2RMQQVU2HHGCYD",
            &mixed,
        ] {
            let err = config_error(&[("CONTRACT_IDS", bad)]);
            assert!(err.contains("CONTRACT_IDS"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn invalid_api_addr_values_are_rejected_by_name() {
        for bad in [
            "",
            "localhost",
            "3000",
            "127.0.0.1",
            "127.0.0.1:",
            "127.0.0.1:abc",
            "127.0.0.1:65536",
            "999.999.999.999:3000",
            "[::1]",
            "not an address",
        ] {
            let err = config_error(&[("API_ADDR", bad)]);
            assert!(err.contains("API_ADDR"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn invalid_events_query_timeout_values_are_rejected_by_name() {
        for bad in [
            "",
            " ",
            "0",
            "-500",
            "not a number",
            "1.5",
            "600001",
            "99999999999",
            "18446744073709551616",
        ] {
            let err = config_error(&[("EVENTS_QUERY_TIMEOUT_MS", bad)]);
            assert!(err.contains("EVENTS_QUERY_TIMEOUT_MS"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn invalid_poll_interval_values_are_rejected_by_name() {
        for bad in ["0", "-1", "not a number", "1.5", "18446744073709551616"] {
            let err = config_error(&[("POLL_INTERVAL_MS", bad)]);
            assert!(err.contains("POLL_INTERVAL_MS"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn invalid_rpc_batch_limit_values_are_rejected_by_name() {
        for bad in ["0", "10001", "99999999999", "-5", "nope", "1.5"] {
            let err = config_error(&[("RPC_BATCH_LIMIT", bad)]);
            assert!(err.contains("RPC_BATCH_LIMIT"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn invalid_database_max_connections_values_are_rejected_by_name() {
        for bad in ["0", "1", "4294967296", "-1", "many", "1.5"] {
            let err = config_error(&[("DATABASE_MAX_CONNECTIONS", bad)]);
            assert!(err.contains("DATABASE_MAX_CONNECTIONS"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn invalid_cors_allowed_origins_values_are_rejected_by_name() {
        for bad in [
            "*",
            "https://*.example.com",
            "localhost:5173",
            "https://",
            "https://example.com/",
            "https://example.com/app",
            "https://user@example.com",
            "https://example.com?x=1",
            "https://example.com#frag",
            "http://localhost:abc",
            "http://localhost:99999",
            "http://localhost:5173, *",
        ] {
            let err = config_error(&[("CORS_ALLOWED_ORIGINS", bad)]);
            assert!(err.contains("CORS_ALLOWED_ORIGINS"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn out_of_range_config_values_report_by_name_and_bounds() {
        for (name, bad, bound) in [
            ("EVENTS_QUERY_TIMEOUT_MS", "600001", "600000ms ceiling"),
            ("POLL_INTERVAL_MS", "0", "between 1 and"),
            ("RPC_BATCH_LIMIT", "10001", "between 1 and 10000"),
            ("DATABASE_MAX_CONNECTIONS", "1", "between 2 and"),
            (
                "DATABASE_MAX_CONNECTIONS",
                "4294967296",
                "between 2 and 4294967295",
            ),
        ] {
            let err = config_error(&[(name, bad)]);
            assert!(err.contains(name), "{name}={bad}: {err}");
            assert!(err.contains(bound), "{name}={bad}: {err}");
        }
    }
}
