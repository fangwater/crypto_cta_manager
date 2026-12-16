use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use sqlx::AssertSqlSafe;
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};

pub(crate) struct TestDatabase {
    admin: PgPool,
    pub(crate) pool: PgPool,
    name: String,
}

impl TestDatabase {
    pub(crate) async fn create() -> Result<Self> {
        let socket = std::env::var("CTA_SCHEMA_TEST_SOCKET")
            .context("set CTA_SCHEMA_TEST_SOCKET to an isolated test cluster")?;
        ensure!(
            socket.starts_with("/tmp/cta-schema-test-")
                && Path::new(&socket).join(".s.PGSQL.15433").exists(),
            "only isolated /tmp/cta-schema-test-* sockets on port 15433 are allowed"
        );
        let user = std::env::var("USER").context("USER must name the local test cluster owner")?;
        let options = PgConnectOptions::new()
            .host(&socket)
            .port(15433)
            .username(&user)
            .database("postgres");
        let admin = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await?;
        let name = format!(
            "cta_schema_test_{}_{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos()
        );
        // Database identifiers contain only a fixed prefix, PID and timestamp.
        // No user-supplied string enters the DDL.
        sqlx::raw_sql(AssertSqlSafe(format!("CREATE DATABASE {name}")))
            .execute(&admin)
            .await?;
        let pool = PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options.database(&name))
            .await?;
        Ok(Self { admin, pool, name })
    }

    pub(crate) async fn remove(self) -> Result<()> {
        self.pool.close().await;
        sqlx::raw_sql(AssertSqlSafe(format!("DROP DATABASE {}", self.name)))
            .execute(&self.admin)
            .await?;
        self.admin.close().await;
        Ok(())
    }
}
