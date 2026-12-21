use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use clap::Parser;
use crypto_cta_manager::{config::AppConfig, monitor};
use serde::Deserialize;
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(name = "cta_monitor")]
#[command(about = "Check CTA market, order, and position execution health")]
struct Args {
    /// Runtime configuration file. Optional monitor settings live in cta-monitor.toml beside it.
    #[arg(long, default_value = "config/cta-manager.toml")]
    config: PathBuf,

    /// Run only the independent disk and memory watchdog without starting Exec checks.
    #[arg(long)]
    disk_only: bool,

    /// Run one check and exit.
    #[arg(long)]
    once: bool,

    /// Print detected issues without reading the DingTalk webhook environment variable or sending.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct MonitorSettings {
    position_check_disabled_sources: BTreeSet<String>,
    confirm_next_poll: monitor::PollConfirmation,
}

impl MonitorSettings {
    fn load(app_config_path: &Path, config: &AppConfig) -> Result<Self> {
        let path = app_config_path.with_file_name("cta-monitor.toml");
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let settings: Self =
            toml::from_str(&raw).with_context(|| format!("parse {}", path.display()))?;
        for id in &settings.position_check_disabled_sources {
            ensure!(
                config.sources.iter().any(|source| &source.id == id),
                "unknown source {id:?} in {}",
                path.display()
            );
        }
        Ok(settings)
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        // No color escape codes in journald/pmdaemon log files.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let args = Args::parse();
    if args.disk_only {
        return monitor::disk::run(&args.config, args.once, args.dry_run).await;
    }
    let config = AppConfig::load(&args.config)?;
    let settings = MonitorSettings::load(&args.config, &config)?;
    monitor::run(
        config,
        &settings.position_check_disabled_sources,
        settings.confirm_next_poll,
        args.once,
        args.dry_run,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_switches_are_optional_and_strict() -> Result<()> {
        let legacy: MonitorSettings = toml::from_str("position_check_disabled_sources = []")?;
        assert!(
            !legacy.confirm_next_poll.stale_orders && !legacy.confirm_next_poll.binance_futures_bbo
        );
        let enabled: MonitorSettings =
            toml::from_str("[confirm_next_poll]\nstale_orders = true\nbinance_futures_bbo = true")?;
        assert!(
            enabled.confirm_next_poll.stale_orders && enabled.confirm_next_poll.binance_futures_bbo
        );
        assert!(toml::from_str::<MonitorSettings>("[confirm_next_poll]\nunknown = true").is_err());
        Ok(())
    }

    #[test]
    fn optional_position_settings_require_exact_source_ids() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let config_path = directory.path().join("cta-manager.toml");
        let settings_path = directory.path().join("cta-monitor.toml");
        let config: AppConfig = toml::from_str(include_str!(
            "../../deploy/crypto_cta_manager/cta-manager.toml"
        ))?;
        assert!(
            MonitorSettings::load(&config_path, &config)?
                .position_check_disabled_sources
                .is_empty()
        );

        fs::write(
            &settings_path,
            r#"position_check_disabled_sources = ["binance_exec_trade01"]"#,
        )?;
        assert_eq!(
            MonitorSettings::load(&config_path, &config)?.position_check_disabled_sources,
            BTreeSet::from(["binance_exec_trade01".into()])
        );

        fs::write(
            &settings_path,
            r#"position_check_disabled_sources = ["unknown"]"#,
        )?;
        let error = MonitorSettings::load(&config_path, &config)
            .err()
            .context("unexpectedly accepted unknown source")?;
        assert!(error.to_string().contains("unknown source \"unknown\""));
        Ok(())
    }
}
