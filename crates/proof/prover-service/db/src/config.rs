use std::{fmt, str::FromStr, time::Duration};

use anyhow::{Context, Result};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use tracing::info;

/// Embedded `PostgreSQL` migrations for `base-prover-service-db`.
static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

/// Database configuration.
#[derive(Clone)]
pub struct DatabaseConfig {
    /// `PostgreSQL` connection options.
    pub connect_options: PgConnectOptions,
    /// Maximum number of connections in the pool.
    pub max_connections: u32,
    /// Timeout for acquiring a connection.
    pub connection_timeout: Duration,
}

impl fmt::Debug for DatabaseConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatabaseConfig")
            .field("host", &self.connect_options.get_host())
            .field("port", &self.connect_options.get_port())
            .field("database", &self.connect_options.get_database())
            .field("username", &self.connect_options.get_username())
            .field("ssl_mode", &self.connect_options.get_ssl_mode())
            .field("max_connections", &self.max_connections)
            .field("connection_timeout", &self.connection_timeout)
            .finish()
    }
}

impl DatabaseConfig {
    /// Default maximum number of connections in the pool.
    pub const DEFAULT_MAX_CONNECTIONS: u32 = 10;

    /// Default timeout in seconds for acquiring a connection.
    pub const DEFAULT_CONNECTION_TIMEOUT_SECS: u64 = 30;

    /// Create database configuration from a `PostgreSQL` connection URL.
    ///
    /// # Errors
    ///
    /// Returns an error if the URL cannot be parsed into [`PgConnectOptions`].
    pub fn from_url(url: &str) -> Result<Self> {
        let connect_options =
            PgConnectOptions::from_str(url).context("failed to parse PostgreSQL connection URL")?;

        Ok(Self {
            connect_options,
            max_connections: Self::DEFAULT_MAX_CONNECTIONS,
            connection_timeout: Duration::from_secs(Self::DEFAULT_CONNECTION_TIMEOUT_SECS),
        })
    }

    /// Create database configuration from environment variables.
    ///
    /// Required environment variables:
    /// - `POSTGRES_HOST`
    /// - `POSTGRES_PORT`
    /// - `POSTGRES_DB`
    /// - `POSTGRES_USER`
    /// - `POSTGRES_PASSWORD`
    ///
    /// Optional environment variables:
    /// - `POSTGRES_SSLMODE` (default: `require`)
    /// - `POSTGRES_MAX_CONNECTIONS` (default: `10`)
    /// - `POSTGRES_CONNECTION_TIMEOUT_SECS` (default: `30`)
    ///
    /// # Errors
    ///
    /// Returns an error if any required environment variable is missing or invalid.
    pub fn from_env() -> Result<Self> {
        Self::from_env_lookup(|key| std::env::var(key).ok())
    }

    fn from_env_lookup<F>(mut get_env: F) -> Result<Self>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let host =
            get_env("POSTGRES_HOST").context("POSTGRES_HOST environment variable is required")?;
        let port_raw =
            get_env("POSTGRES_PORT").context("POSTGRES_PORT environment variable is required")?;
        let port: u16 = port_raw
            .parse()
            .with_context(|| format!("POSTGRES_PORT must be a valid u16, got '{port_raw}'"))?;
        if port == 0 {
            anyhow::bail!("POSTGRES_PORT must be greater than 0");
        }
        let db = get_env("POSTGRES_DB").context("POSTGRES_DB environment variable is required")?;
        let user =
            get_env("POSTGRES_USER").context("POSTGRES_USER environment variable is required")?;
        let password = get_env("POSTGRES_PASSWORD")
            .context("POSTGRES_PASSWORD environment variable is required")?;

        let ssl_mode = match get_env("POSTGRES_SSLMODE") {
            Some(raw) => PgSslMode::from_str(&raw)
                .with_context(|| format!("POSTGRES_SSLMODE is invalid: '{raw}'"))?,
            None => PgSslMode::Require,
        };

        let max_connections = match get_env("POSTGRES_MAX_CONNECTIONS") {
            Some(raw) => {
                let parsed: u32 = raw.parse().with_context(|| {
                    format!("POSTGRES_MAX_CONNECTIONS must be a valid u32, got '{raw}'")
                })?;
                if parsed == 0 {
                    anyhow::bail!("POSTGRES_MAX_CONNECTIONS must be greater than 0");
                }
                parsed
            }
            None => Self::DEFAULT_MAX_CONNECTIONS,
        };

        let connection_timeout_secs = match get_env("POSTGRES_CONNECTION_TIMEOUT_SECS") {
            Some(raw) => {
                let parsed: u64 = raw.parse().with_context(|| {
                    format!("POSTGRES_CONNECTION_TIMEOUT_SECS must be a valid u64, got '{raw}'")
                })?;
                if parsed == 0 {
                    anyhow::bail!("POSTGRES_CONNECTION_TIMEOUT_SECS must be greater than 0");
                }
                parsed
            }
            None => Self::DEFAULT_CONNECTION_TIMEOUT_SECS,
        };

        let connect_options = PgConnectOptions::new()
            .host(&host)
            .port(port)
            .database(&db)
            .username(&user)
            .password(&password)
            .ssl_mode(ssl_mode);

        Ok(Self {
            connect_options,
            max_connections,
            connection_timeout: Duration::from_secs(connection_timeout_secs),
        })
    }

    /// Initialize database connection pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection cannot be established.
    pub async fn init_pool(&self) -> Result<PgPool> {
        info!(
            host = %self.connect_options.get_host(),
            port = self.connect_options.get_port(),
            database = ?self.connect_options.get_database(),
            username = %self.connect_options.get_username(),
            ssl_mode = ?self.connect_options.get_ssl_mode(),
            max_connections = self.max_connections,
            connection_timeout_secs = self.connection_timeout.as_secs(),
            "connecting to database"
        );

        let pool = PgPoolOptions::new()
            .max_connections(self.max_connections)
            .acquire_timeout(self.connection_timeout)
            .connect_with(self.connect_options.clone())
            .await
            .context("failed to connect to database")?;

        info!("database connection pool initialized");
        Ok(pool)
    }

    /// Apply embedded SQL migrations to the given connection pool.
    ///
    /// # Errors
    ///
    /// Returns an error if any migration fails to apply.
    pub async fn run_migrations(pool: &PgPool) -> Result<()> {
        info!("running prover-service database migrations");
        MIGRATOR.run(pool).await.context("failed to run database migrations")?;
        info!("prover-service database migrations complete");
        Ok(())
    }

    /// Verify that the database is reachable by executing `SELECT 1`.
    ///
    /// # Errors
    ///
    /// Returns an error if the health check query fails.
    pub async fn check_health(pool: &PgPool) -> Result<()> {
        sqlx::query("SELECT 1").execute(pool).await.context("database health check failed")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn base_env() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("POSTGRES_HOST", "db.internal"),
            ("POSTGRES_PORT", "5432"),
            ("POSTGRES_DB", "prover"),
            ("POSTGRES_USER", "prover_user"),
            ("POSTGRES_PASSWORD", "plain-secret"),
        ])
    }

    fn from_map(env: &HashMap<&str, &str>) -> Result<DatabaseConfig> {
        DatabaseConfig::from_env_lookup(|key| env.get(key).map(|value| (*value).to_string()))
    }

    #[test]
    fn from_env_handles_special_character_passwords_and_redacts_debug() {
        let mut env = base_env();
        let special_password = "p@ss:w/ord?with#special%chars&more=1";
        env.insert("POSTGRES_PASSWORD", special_password);

        let config = from_map(&env).expect("special-character password should be accepted");

        assert_eq!(config.connect_options.get_host(), "db.internal");
        assert_eq!(config.connect_options.get_port(), 5432);
        assert_eq!(config.connect_options.get_database(), Some("prover"));
        assert_eq!(config.connect_options.get_username(), "prover_user");
        assert!(matches!(config.connect_options.get_ssl_mode(), PgSslMode::Require));
        assert_eq!(config.max_connections, DatabaseConfig::DEFAULT_MAX_CONNECTIONS);
        assert_eq!(
            config.connection_timeout,
            Duration::from_secs(DatabaseConfig::DEFAULT_CONNECTION_TIMEOUT_SECS)
        );

        let debug_output = format!("{config:?}");
        assert!(!debug_output.contains(special_password), "Debug output must not leak password");
        assert!(!debug_output.contains("p@ss"), "Debug output must not leak password prefix");
        assert!(debug_output.contains("db.internal"));
        assert!(debug_output.contains("prover_user"));
    }

    #[test]
    fn from_env_parses_pool_tuning_and_sslmode() {
        let mut env = base_env();
        env.insert("POSTGRES_SSLMODE", "disable");
        env.insert("POSTGRES_MAX_CONNECTIONS", "25");
        env.insert("POSTGRES_CONNECTION_TIMEOUT_SECS", "12");

        let config = from_map(&env).expect("valid optional env vars should parse");

        assert!(matches!(config.connect_options.get_ssl_mode(), PgSslMode::Disable));
        assert_eq!(config.max_connections, 25);
        assert_eq!(config.connection_timeout, Duration::from_secs(12));
    }

    #[test]
    fn from_env_rejects_zero_and_invalid_numeric_values() {
        for (key, value) in [
            ("POSTGRES_PORT", "0"),
            ("POSTGRES_PORT", "not-a-port"),
            ("POSTGRES_MAX_CONNECTIONS", "0"),
            ("POSTGRES_MAX_CONNECTIONS", "abc"),
            ("POSTGRES_CONNECTION_TIMEOUT_SECS", "0"),
            ("POSTGRES_CONNECTION_TIMEOUT_SECS", "-5"),
            ("POSTGRES_SSLMODE", "bogus"),
        ] {
            let mut env = base_env();
            env.insert(key, value);
            assert!(from_map(&env).is_err(), "{key}={value} should be rejected");
        }
    }

    #[test]
    fn from_url_parses_connection_options() {
        let config = DatabaseConfig::from_url(
            "postgres://prover:secret@127.0.0.1:5433/prover?sslmode=disable",
        )
        .expect("valid URL should parse");

        assert_eq!(config.connect_options.get_host(), "127.0.0.1");
        assert_eq!(config.connect_options.get_port(), 5433);
        assert_eq!(config.connect_options.get_database(), Some("prover"));
        assert_eq!(config.connect_options.get_username(), "prover");
        assert!(matches!(config.connect_options.get_ssl_mode(), PgSslMode::Disable));
    }
}
