use std::{
    env::VarError,
    fmt,
    num::{NonZeroU16, NonZeroU32, NonZeroU64},
    str::FromStr,
    time::Duration,
};

use anyhow::{Context, Result};
use sqlx::{
    PgPool,
    postgres::{PgConnectOptions, PgPoolOptions, PgSslMode},
};
use tracing::info;

/// Database configuration.
///
/// Discrete fields rather than a connection URL so passwords containing URL-reserved
/// characters (`@`, `:`, `/`, `?`, `#`, `%`) are passed to `PostgreSQL` verbatim and
/// never leak in [`fmt::Debug`] output or logs.
#[derive(Clone)]
pub struct DatabaseConfig {
    /// `PostgreSQL` host or IP address.
    pub host: String,
    /// `PostgreSQL` port.
    pub port: u16,
    /// Database name.
    pub database: String,
    /// Role to authenticate as.
    pub username: String,
    /// Password for `username`.
    pub password: String,
    /// TLS mode.
    pub ssl_mode: PgSslMode,
    /// Maximum number of connections in the pool.
    pub max_connections: NonZeroU32,
    /// Timeout for acquiring a connection.
    pub connection_timeout: Duration,
}

impl fmt::Debug for DatabaseConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatabaseConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("database", &self.database)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("ssl_mode", &self.ssl_mode)
            .field("max_connections", &self.max_connections.get())
            .field("connection_timeout", &self.connection_timeout)
            .finish()
    }
}

impl DatabaseConfig {
    /// Default maximum number of connections in the pool.
    pub const DEFAULT_MAX_CONNECTIONS: NonZeroU32 = NonZeroU32::new(10).unwrap();

    /// Default timeout for acquiring a connection from the pool.
    pub const DEFAULT_CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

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
        Self::from_env_lookup(|key| std::env::var(key))
    }

    fn optional_env<F>(get_env: &mut F, key: &str) -> Result<Option<String>>
    where
        F: FnMut(&str) -> std::result::Result<String, VarError>,
    {
        match get_env(key) {
            Ok(value) => Ok(Some(value)),
            Err(VarError::NotPresent) => Ok(None),
            Err(VarError::NotUnicode(_)) => {
                anyhow::bail!("{key} environment variable is not valid UTF-8")
            }
        }
    }

    fn required_env<F>(get_env: &mut F, key: &str) -> Result<String>
    where
        F: FnMut(&str) -> std::result::Result<String, VarError>,
    {
        Self::optional_env(get_env, key)?
            .with_context(|| format!("{key} environment variable is required"))
    }

    fn required_unpadded_env<F>(get_env: &mut F, key: &str) -> Result<String>
    where
        F: FnMut(&str) -> std::result::Result<String, VarError>,
    {
        let value = Self::required_env(get_env, key)?;
        if value.trim().is_empty() {
            anyhow::bail!("{key} environment variable must not be empty");
        }
        if value != value.trim() {
            anyhow::bail!(
                "{key} environment variable must not have leading or trailing whitespace"
            );
        }
        Ok(value)
    }

    fn optional_positive_env<T, F>(get_env: &mut F, key: &str) -> Result<Option<T>>
    where
        T: FromStr,
        T::Err: std::error::Error + Send + Sync + 'static,
        F: FnMut(&str) -> std::result::Result<String, VarError>,
    {
        Self::optional_env(get_env, key)?
            .map(|raw| {
                raw.parse()
                    .with_context(|| format!("{key} must be a positive integer, got '{raw}'"))
            })
            .transpose()
    }

    fn from_env_lookup<F>(mut get_env: F) -> Result<Self>
    where
        F: FnMut(&str) -> std::result::Result<String, VarError>,
    {
        let host = Self::required_unpadded_env(&mut get_env, "POSTGRES_HOST")?;
        let port_raw = Self::required_unpadded_env(&mut get_env, "POSTGRES_PORT")?;
        let port = port_raw
            .parse::<NonZeroU16>()
            .with_context(|| {
                format!("POSTGRES_PORT must be an integer in 1..=65535, got '{port_raw}'")
            })?
            .get();
        let database = Self::required_unpadded_env(&mut get_env, "POSTGRES_DB")?;
        let username = Self::required_unpadded_env(&mut get_env, "POSTGRES_USER")?;
        let password = Self::required_env(&mut get_env, "POSTGRES_PASSWORD")?;
        if password.is_empty() {
            anyhow::bail!("POSTGRES_PASSWORD environment variable must not be empty");
        }
        if password.contains(['\t', '\n', '\r']) {
            anyhow::bail!(
                "POSTGRES_PASSWORD environment variable must not contain tabs or newlines"
            );
        }

        let ssl_mode = match Self::optional_env(&mut get_env, "POSTGRES_SSLMODE")? {
            Some(raw) => PgSslMode::from_str(&raw)
                .with_context(|| format!("POSTGRES_SSLMODE is invalid: '{raw}'"))?,
            None => PgSslMode::Require,
        };

        let max_connections =
            Self::optional_positive_env(&mut get_env, "POSTGRES_MAX_CONNECTIONS")?
                .unwrap_or(Self::DEFAULT_MAX_CONNECTIONS);
        let connection_timeout = Self::optional_positive_env::<NonZeroU64, _>(
            &mut get_env,
            "POSTGRES_CONNECTION_TIMEOUT_SECS",
        )?
        .map_or(Self::DEFAULT_CONNECTION_TIMEOUT, |secs| Duration::from_secs(secs.get()));

        Ok(Self {
            host,
            port,
            database,
            username,
            password,
            ssl_mode,
            max_connections,
            connection_timeout,
        })
    }

    /// Build `sqlx` connection options without reading `~/.pgpass`.
    #[must_use]
    pub fn connect_options(&self) -> PgConnectOptions {
        PgConnectOptions::new_without_pgpass()
            .host(&self.host)
            .port(self.port)
            .database(&self.database)
            .username(&self.username)
            .password(&self.password)
            .ssl_mode(self.ssl_mode)
    }

    /// Initialize database connection pool.
    ///
    /// # Errors
    ///
    /// Returns an error if the connection cannot be established.
    pub async fn init_pool(&self) -> Result<PgPool> {
        info!(
            host = %self.host,
            port = self.port,
            database = %self.database,
            username = %self.username,
            ssl_mode = ?self.ssl_mode,
            max_connections = self.max_connections.get(),
            connection_timeout = ?self.connection_timeout,
            "connecting to database"
        );

        let pool = PgPoolOptions::new()
            .max_connections(self.max_connections.get())
            .acquire_timeout(self.connection_timeout)
            .connect_with(self.connect_options())
            .await
            .context("failed to connect to database")?;

        info!("database connection pool initialized");
        Ok(pool)
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, ffi::OsString};

    use sqlx::ConnectOptions;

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
        DatabaseConfig::from_env_lookup(|key| {
            env.get(key).map(|value| (*value).to_string()).ok_or(VarError::NotPresent)
        })
    }

    fn percent_decode(input: &str) -> String {
        let mut bytes = Vec::with_capacity(input.len());
        let mut raw = input.as_bytes().iter().copied();
        while let Some(byte) = raw.next() {
            if byte == b'%' {
                let hi = raw.next().expect("percent-encoded sequence must have high hex nibble");
                let lo = raw.next().expect("percent-encoded sequence must have low hex nibble");
                let hex = [hi, lo];
                let hex_str =
                    std::str::from_utf8(&hex).expect("percent-encoded hex nibbles must be ASCII");
                bytes.push(
                    u8::from_str_radix(hex_str, 16)
                        .expect("percent-encoded sequence must be valid hex"),
                );
            } else {
                bytes.push(byte);
            }
        }
        String::from_utf8(bytes).expect("decoded password must be valid UTF-8")
    }

    fn options_password(options: &PgConnectOptions) -> String {
        let url = options.to_url_lossy();
        let encoded = url.password().expect("connect options should carry password");
        percent_decode(encoded)
    }

    #[test]
    fn from_env_preserves_special_character_passwords_and_redacts_debug() {
        let mut env = base_env();
        let special_password = "p@ss:w/ord?with#special%chars&more=1";
        env.insert("POSTGRES_PASSWORD", special_password);

        let config = from_map(&env).expect("special-character password should be accepted");

        assert_eq!(config.host, "db.internal");
        assert_eq!(config.port, 5432);
        assert_eq!(config.database, "prover");
        assert_eq!(config.username, "prover_user");
        assert_eq!(config.password, special_password);
        assert!(matches!(config.ssl_mode, PgSslMode::Require));
        assert_eq!(config.max_connections, DatabaseConfig::DEFAULT_MAX_CONNECTIONS);
        assert_eq!(config.connection_timeout, DatabaseConfig::DEFAULT_CONNECTION_TIMEOUT);

        let options = config.connect_options();
        assert_eq!(options.get_host(), "db.internal");
        assert_eq!(options.get_port(), 5432);
        assert_eq!(options.get_database(), Some("prover"));
        assert_eq!(options.get_username(), "prover_user");
        assert!(matches!(options.get_ssl_mode(), PgSslMode::Require));
        assert_eq!(options_password(&options), special_password);

        let debug_output = format!("{config:?}");
        assert!(!debug_output.contains(special_password), "Debug output must not leak password");
        assert!(!debug_output.contains("p@ss"), "Debug output must not leak password prefix");
        assert!(debug_output.contains("[REDACTED]"));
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

        assert!(matches!(config.ssl_mode, PgSslMode::Disable));
        assert_eq!(config.max_connections.get(), 25);
        assert_eq!(config.connection_timeout, Duration::from_secs(12));
    }

    #[test]
    fn from_env_rejects_missing_blank_and_padded_required_vars() {
        for key in
            ["POSTGRES_HOST", "POSTGRES_PORT", "POSTGRES_DB", "POSTGRES_USER", "POSTGRES_PASSWORD"]
        {
            let mut env = base_env();
            env.remove(key);
            assert!(from_map(&env).is_err(), "missing {key} should be rejected");
        }

        for (key, valid) in [
            ("POSTGRES_HOST", "db.internal"),
            ("POSTGRES_PORT", "5432"),
            ("POSTGRES_DB", "prover"),
            ("POSTGRES_USER", "prover_user"),
        ] {
            for blank in ["", "   "] {
                let mut env = base_env();
                env.insert(key, blank);
                assert!(from_map(&env).is_err(), "blank {key}={blank:?} should be rejected");
            }
            for padded in [format!(" {valid}"), format!("{valid} "), format!("{valid}\n")] {
                let mut env = base_env();
                env.insert(key, padded.as_str());
                let err = from_map(&env).expect_err("padded required env var should be rejected");
                assert!(
                    err.to_string().contains("leading or trailing whitespace"),
                    "expected whitespace error for {key}={padded:?}, got: {err}"
                );
            }
        }
    }

    #[test]
    fn from_env_validates_password_without_leaking_value() {
        let mut env = base_env();
        env.insert("POSTGRES_PASSWORD", "");
        assert!(from_map(&env).is_err(), "empty POSTGRES_PASSWORD should be rejected");

        // Space-padded passwords are kept verbatim rather than trimmed.
        let mut env = base_env();
        let padded_password = " padded-secret ";
        env.insert("POSTGRES_PASSWORD", padded_password);
        let config = from_map(&env).expect("space-padded password should be accepted");
        assert_eq!(config.password, padded_password);
        assert_eq!(options_password(&config.connect_options()), padded_password);

        // Mounted secret files commonly carry a trailing newline that URL parsing used to strip.
        let secret_marker = "do-not-leak-password";
        for bad_password in [
            format!("{secret_marker}\n"),
            format!("{secret_marker}\r\n"),
            format!("{secret_marker}\r"),
            format!("\t{secret_marker}"),
        ] {
            let mut env = base_env();
            env.insert("POSTGRES_PASSWORD", bad_password.as_str());
            let err = from_map(&env)
                .expect_err("POSTGRES_PASSWORD containing tabs or newlines should be rejected");
            let message = err.to_string();
            assert!(
                message.contains("must not contain tabs or newlines"),
                "expected tab/newline error for {bad_password:?}, got: {message}"
            );
            assert!(
                !message.contains(secret_marker),
                "POSTGRES_PASSWORD validation error must not leak raw password"
            );
        }
    }

    #[test]
    fn from_env_rejects_non_unicode_vars_without_leaking_values() {
        let env = base_env();
        let secret_marker = "do-not-leak-secret";

        for bad_key in [
            "POSTGRES_HOST",
            "POSTGRES_PASSWORD",
            "POSTGRES_SSLMODE",
            "POSTGRES_MAX_CONNECTIONS",
            "POSTGRES_CONNECTION_TIMEOUT_SECS",
        ] {
            let err = DatabaseConfig::from_env_lookup(|key| {
                if key == bad_key {
                    Err(VarError::NotUnicode(OsString::from(secret_marker)))
                } else {
                    env.get(key).map(|value| (*value).to_string()).ok_or(VarError::NotPresent)
                }
            })
            .expect_err("non-UTF-8 env var should be rejected");

            let message = err.to_string();
            assert!(
                message.contains("not valid UTF-8"),
                "expected UTF-8 error for {bad_key}, got: {message}"
            );
            assert!(
                !message.contains(secret_marker),
                "UTF-8 error for {bad_key} must not leak raw env value"
            );
        }
    }

    #[test]
    fn from_env_rejects_zero_and_invalid_values() {
        for (key, value) in [
            ("POSTGRES_PORT", "0"),
            ("POSTGRES_PORT", "not-a-port"),
            ("POSTGRES_MAX_CONNECTIONS", "0"),
            ("POSTGRES_MAX_CONNECTIONS", ""),
            ("POSTGRES_CONNECTION_TIMEOUT_SECS", "0"),
            ("POSTGRES_CONNECTION_TIMEOUT_SECS", ""),
            ("POSTGRES_SSLMODE", "bogus"),
            ("POSTGRES_SSLMODE", ""),
        ] {
            let mut env = base_env();
            env.insert(key, value);
            assert!(from_map(&env).is_err(), "{key}={value} should be rejected");
        }
    }
}
