use anyhow::{bail, Result};
use std::{env, fmt};

#[derive(Clone)]
pub struct Config {
    pub database_url: String,
    pub soroban_rpc_url: String,
    pub contract_ids: Vec<String>,
}

// Hand-written so `{:?}` never prints the database URL (it holds the password).
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("database_url", &"<redacted>")
            .field("soroban_rpc_url", &self.soroban_rpc_url)
            .field("contract_ids", &self.contract_ids)
            .finish()
    }
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let database_url = env::var("DATABASE_URL")
            .map_err(|_| anyhow::anyhow!("DATABASE_URL environment variable not set"))?;

        let soroban_rpc_url = env::var("SOROBAN_RPC_URL")
            .map_err(|_| anyhow::anyhow!("SOROBAN_RPC_URL environment variable not set"))?;

        let contract_ids_str = env::var("CONTRACT_IDS")
            .map_err(|_| anyhow::anyhow!("CONTRACT_IDS environment variable not set"))?;

        let contract_ids: Vec<String> = contract_ids_str
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        if contract_ids.is_empty() {
            bail!("CONTRACT_IDS must contain at least one contract ID");
        }

        Ok(Config {
            database_url,
            soroban_rpc_url,
            contract_ids,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_config_from_env() {
        env::set_var("DATABASE_URL", "postgres://localhost/test");
        env::set_var("SOROBAN_RPC_URL", "https://soroban-rpc.stellar.org");
        env::set_var("CONTRACT_IDS", "CA123,CA456");

        let config = Config::from_env();
        assert!(config.is_ok());

        let cfg = config.unwrap();
        assert_eq!(cfg.contract_ids.len(), 2);
    }

    #[test]
    fn debug_output_redacts_database_url() {
        let cfg = Config {
            database_url: "postgres://user:s3cret@localhost/db".to_string(),
            soroban_rpc_url: "https://example.org".to_string(),
            contract_ids: vec!["CA123".to_string()],
        };
        let out = format!("{cfg:?}");
        assert!(!out.contains("s3cret"));
        assert!(out.contains("<redacted>"));
    }
}
