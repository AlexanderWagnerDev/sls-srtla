// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
//! The binary: argument parsing, startup sequence and signal handling.
//!
//! Startup order matters and is the same in every mode:
//!
//! 1. Configuration, validated.
//! 2. Database, fail-closed.
//! 3. Auth snapshot, so no listener ever runs without keys.
//! 4. SRT workers, then listeners, then the SRTLA receiver.
//! 5. HTTP last, because it reports on everything else.
//!
//! A failure at any step exits with code 78 (`EX_CONFIG`) and a message that names
//! the file and the problem.

use clap::Parser;
use server::auth::{Auth, BruteForce};
use server::config::{Config, ConfigError};
use server::db::Store;
use server::runtime::Server;
use server::secret::SecretBox;
use server::{EXIT_CONFIG, VERSION};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Parser)]
#[command(name = "sls-srtla", version = VERSION, about = "SRT streaming server with SRTLA link aggregation")]
struct Cli {
    /// Configuration file (TOML).
    #[arg(short, long, env = "SLS_CONFIG", default_value = "sls-srtla.toml")]
    config: PathBuf,
    /// Run with development defaults: create the database, bind to loopback.
    #[arg(long)]
    dev: bool,
    /// Print the effective configuration and exit.
    #[arg(long)]
    print_config: bool,
    /// Check the configuration and the database, then exit.
    #[arg(long)]
    check: bool,
    /// Override the API listen address.
    #[arg(long)]
    api_listen: Option<SocketAddr>,
    /// Read an `sls.conf`, translate it, print the resulting TOML on stdout and exit.
    ///
    /// This is the migration path from SLS: the settings are mapped, the streams
    /// are not, because `sls.conf` holds no stream names. Create those with
    /// `POST /api/v1/streams`.
    #[arg(long, value_name = "PATH")]
    sls_config: Option<PathBuf>,
}

fn main() -> std::process::ExitCode {
    let cli = Cli::parse();
    init_tracing();

    if let Some(path) = &cli.sls_config {
        return import_sls_config(path);
    }

    let config = match load_config(&cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("sls-srtla: {e}");
            return std::process::ExitCode::from(EXIT_CONFIG);
        }
    };

    if cli.print_config {
        match toml::to_string_pretty(&config) {
            Ok(text) => println!("{text}"),
            Err(e) => {
                eprintln!("sls-srtla: cannot serialise the configuration: {e}");
                return std::process::ExitCode::from(EXIT_CONFIG);
            }
        }
        return std::process::ExitCode::SUCCESS;
    }

    if cli.check {
        // Check means check: this path must not import, migrate or mint a key.
        match server::db::check(
            &config.database.path,
            config.database.create_if_missing,
            config.database.import_sls,
            config.compatibility.legacy_publisher_aliases
                || config.compatibility.legacy_stats_mode.is_enabled(),
        ) {
            Ok(report) => {
                if report.would_create {
                    println!(
                        "configuration is usable; {} does not exist and would be created",
                        config.database.path.display()
                    );
                } else {
                    println!(
                        "configuration and database are usable ({} streams, {} api keys)",
                        report.streams, report.api_keys
                    );
                    if report.sls_import_pending {
                        println!(
                            "SLS import pending: {} publishers, {} api keys; nothing was changed",
                            report.sls_publishers, report.sls_api_keys
                        );
                    }
                }
                return std::process::ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("sls-srtla: {e}");
                return std::process::ExitCode::from(EXIT_CONFIG);
            }
        }
    }

    let secret_path = config.database.path.with_extension("key");
    let secrets = match SecretBox::open_if_exists(&secret_path) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("sls-srtla: cannot use {}: {e}", secret_path.display());
            return std::process::ExitCode::from(EXIT_CONFIG);
        }
    };

    let (store, report) = match Store::open_with_legacy_compatibility(
        &config.database.path,
        config.database.create_if_missing,
        config.database.import_sls,
        config.database.backup_before_import,
        config.database.admin_key_file.as_deref(),
        config.compatibility.legacy_publisher_aliases,
        config.compatibility.legacy_stats_mode,
    ) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("sls-srtla: {e}");
            return std::process::ExitCode::from(EXIT_CONFIG);
        }
    };
    if report.imported_sls {
        tracing::info!(
            streams = report.streams,
            api_keys = report.api_keys,
            legacy_aliases = report.legacy_aliases_imported,
            "SLS database imported"
        );
    }
    if let Some(backup) = &report.backup {
        tracing::info!(path = %backup.display(), "database backed up");
    }
    if let Some(key) = &report.admin_key {
        // Printed exactly once, on stderr, never logged again. A key read from
        // database.admin_key_file never reaches report.admin_key.
        eprintln!("sls-srtla: generated admin API key: {}", key.plaintext);
        eprintln!("sls-srtla: store it now; it is not shown again");
    }

    let auth = Arc::new(Auth::new(
        store.snapshot(),
        secrets,
        BruteForce::new(10, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(10, Duration::from_secs(60), Duration::from_secs(60)),
        BruteForce::new(10, Duration::from_secs(60), Duration::from_secs(60)),
    ));
    let real_peer = server::srtla_glue::RealPeer::new();

    let mut srv = match Server::start(
        config.clone(),
        Arc::clone(&store),
        Arc::clone(&auth),
        Arc::clone(&real_peer),
    ) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("sls-srtla: {e}");
            return std::process::ExitCode::from(EXIT_CONFIG);
        }
    };

    // SRTLA, if enabled. The receiver forwards into the *internal* loopback
    // listener, never the public one: see SRTLA-ARCHITECTURE §3. The listen
    // callback resolves the group's real uplink addresses through the map the
    // SRTLA thread keeps in sync, and writes the group's link statistics into the
    // status object the API reads.
    if config.srtla.enabled {
        let Some(internal) = srv.internal_addr() else {
            eprintln!("sls-srtla: SRTLA is enabled but no internal listener was bound");
            srv.shutdown();
            return std::process::ExitCode::from(EXIT_CONFIG);
        };
        let status = srv.srtla_status();
        match server::srtla_glue::spawn(
            config.srtla.listen,
            internal,
            config.srtla.receiver.to_receiver_config(),
            status,
            Arc::clone(&real_peer),
        ) {
            Ok(handle) => srv.attach_srtla(handle),
            Err(e) => {
                eprintln!("sls-srtla: {e}");
                srv.shutdown();
                return std::process::ExitCode::from(EXIT_CONFIG);
            }
        }
    }

    // Webhooks are optional: if their thread cannot start, the server still runs
    // and the reason is logged. `start_webhooks` also installs the registry
    // transition hook, so a state change is published whichever code path causes
    // it, and returns the shared state the HTTP layer must use.
    let shared = srv.start_webhooks();
    let maintenance = srv.spawn_maintenance();
    let api_listen = cli.api_listen.unwrap_or(config.api.listen);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(config.server.control_threads)
        .enable_all()
        .build();

    let rt = match runtime {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("sls-srtla: cannot build the control runtime: {e}");
            srv.shutdown();
            return std::process::ExitCode::from(EXIT_CONFIG);
        }
    };

    // Bind before reporting ready: a port that is taken must stop the start, not
    // leave a server that looks healthy and has no API.
    let api_listener = match rt.block_on(async { server::api::bind(api_listen) }) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("sls-srtla: cannot bind the HTTP API on {api_listen}: {e}");
            srv.request_stop();
            srv.shutdown();
            let _ = maintenance.join();
            return std::process::ExitCode::from(EXIT_CONFIG);
        }
    };
    let api_handle = rt.spawn(serve_api(Arc::clone(&shared), api_listener));

    // Signals: SIGTERM and SIGINT both begin the graceful path, SIGHUP reloads the
    // settings that can change without rebinding.
    let (tx, rx) = std::sync::mpsc::channel::<Signal>();
    install_signals(tx);

    eprintln!(
        "sls-srtla {} ready: ingest and egress bound, api on {}",
        VERSION, api_listen
    );
    // Block the main thread until a stop arrives; a reload loops in place.
    while let Ok(signal) = rx.recv() {
        let Signal::Reload = signal else { break };
        match Config::load(&cli.config) {
            Ok(next) => match next.validate() {
                Ok(()) => {
                    let needs_restart = srv.apply_reload(&next);
                    // The auth snapshot is reloaded too: a stream or key added by
                    // an external process becomes visible now.
                    srv.shared().auth.reload(srv.shared().store.snapshot());
                    if needs_restart.is_empty() {
                        tracing::info!("configuration reloaded");
                    } else {
                        tracing::warn!(
                            needs_restart = %needs_restart.join(", "),
                            "configuration reloaded; these need a restart"
                        );
                    }
                }
                Err(e) => {
                    tracing::error!(error = %e, "SIGHUP: the new configuration is invalid; keeping the running one")
                }
            },
            Err(e) => {
                tracing::error!(error = %e, "SIGHUP: cannot read the configuration; keeping the running one")
            }
        }
    }

    tracing::info!("shutting down");
    // The HTTP task stays alive while the server drains, so /healthz and
    // /readyz can report draining during shutdown_grace.
    srv.shutdown();
    let _ = maintenance.join();
    rt.block_on(async {
        api_handle.abort();
    });
    rt.shutdown_timeout(Duration::from_secs(2));
    // Requests were still answered while the server drained.
    if !store.audit().flush() {
        tracing::error!("the last access log rows are not stored");
    }
    std::process::ExitCode::SUCCESS
}

/// Translate an `sls.conf` into this server's TOML and print it.
///
/// The report goes to stderr so the TOML on stdout can be redirected straight into
/// a configuration file.
fn import_sls_config(path: &Path) -> std::process::ExitCode {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("sls-srtla: cannot read {}: {e}", path.display());
            return std::process::ExitCode::from(EXIT_CONFIG);
        }
    };
    let mut config = Config::default();
    let report = match server::sls_conf::apply(&text, &mut config) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("sls-srtla: {}: {e}", path.display());
            return std::process::ExitCode::from(EXIT_CONFIG);
        }
    };
    if let Err(e) = config.validate() {
        eprintln!("sls-srtla: the translated configuration is invalid: {e}");
        return std::process::ExitCode::from(EXIT_CONFIG);
    }
    match toml::to_string_pretty(&config) {
        Ok(text) => println!("{text}"),
        Err(e) => {
            eprintln!("sls-srtla: cannot serialise the configuration: {e}");
            return std::process::ExitCode::from(EXIT_CONFIG);
        }
    }
    eprintln!("== applied");
    for line in &report.applied {
        eprintln!("   {line}");
    }
    if !report.ignored.is_empty() {
        eprintln!("== not translated");
        for i in &report.ignored {
            eprintln!("   {} = {} : {}", i.key, i.value, i.why);
        }
    }
    if !report.unknown.is_empty() {
        eprintln!("== unknown directives (kept as this server's defaults)");
        for u in &report.unknown {
            eprintln!("   {u}");
        }
    }
    eprintln!(
        "note: streams are not imported. `sls.conf` names domains and apps, not streams;\n\
         \x20     create each stream with POST /api/v1/streams."
    );
    std::process::ExitCode::SUCCESS
}

fn load_config(cli: &Cli) -> Result<Config, ConfigError> {
    let mut config = if cli.config.exists() {
        Config::load(&cli.config)?
    } else if cli.dev {
        let mut c = Config::default();
        c.database.path = PathBuf::from("sls-srtla.dev.db");
        c.database.create_if_missing = true;
        c.ingest.listen = "127.0.0.1:4001".parse().expect("static");
        c.egress.listen = "127.0.0.1:4000".parse().expect("static");
        c.api.listen = "127.0.0.1:8080".parse().expect("static");
        c.validate()?;
        c
    } else {
        return Err(ConfigError::Read {
            path: cli.config.clone(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "file not found; pass --dev for a development configuration or create one",
            ),
        });
    };
    if let Some(addr) = cli.api_listen {
        config.api.listen = addr;
        config.validate()?;
    }
    Ok(config)
}

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
    srt::install_log_bridge(libsrt_log_level(
        tracing::level_filters::LevelFilter::current(),
    ));
}

/// Level libsrt logs at. Its notes are per-packet chatter, so at the default
/// `info` only warnings and errors are forwarded; `debug` opens it up.
fn libsrt_log_level(max: tracing::level_filters::LevelFilter) -> tracing::Level {
    if max >= tracing::level_filters::LevelFilter::DEBUG {
        tracing::Level::DEBUG
    } else {
        tracing::Level::WARN
    }
}

/// What a signal asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signal {
    Stop,
    Reload,
}

#[cfg(unix)]
fn install_signals(tx: std::sync::mpsc::Sender<Signal>) {
    let mut signals = match signal_hook::iterator::Signals::new([
        signal_hook::consts::SIGTERM,
        signal_hook::consts::SIGINT,
        signal_hook::consts::SIGHUP,
    ]) {
        Ok(s) => s,
        Err(e) => {
            tracing::error!(error = %e, "cannot install signal handlers");
            return;
        }
    };
    std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            for signal in signals.forever() {
                let what = if signal == signal_hook::consts::SIGHUP {
                    Signal::Reload
                } else {
                    // A first stop exits the loop; the shutdown path runs once.
                    let _ = tx.send(Signal::Stop);
                    break;
                };
                if tx.send(what).is_err() {
                    break;
                }
            }
        })
        .ok();
}

#[cfg(not(unix))]
fn install_signals(tx: std::sync::mpsc::Sender<Signal>) {
    // Windows has no SIGTERM and no interrupt handler is installed here: a
    // service wrapper stops the process. The sender must stay alive, see
    // `ctrlc_lite`.
    if let Err(e) = ctrlc_lite(Arc::new(move || {
        let _ = tx.send(Signal::Stop);
    })) {
        tracing::error!(error = %e, "cannot install the interrupt handler");
    }
}

#[cfg(not(unix))]
fn ctrlc_lite(handler: Arc<dyn Fn() + Send + Sync>) -> std::io::Result<()> {
    // Documented limitation: on Windows use a service wrapper. The handler owns
    // the only sender of the signal channel, so it is kept for the life of the
    // process: dropping it would disconnect the channel and end the main loop
    // immediately after startup.
    static HANDLER: std::sync::OnceLock<Arc<dyn Fn() + Send + Sync>> = std::sync::OnceLock::new();
    let _ = HANDLER.set(handler);
    Ok(())
}

async fn serve_api(
    shared: Arc<server::runtime::Shared>,
    listener: tokio::net::TcpListener,
) -> std::io::Result<()> {
    let router = server::api::router(shared);
    if let Ok(addr) = listener.local_addr() {
        tracing::info!(%addr, "HTTP API listening");
    }
    let result = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await;
    if let Err(e) = &result {
        tracing::error!(error = %e, "HTTP API stopped");
    }
    result
}

#[cfg(test)]
mod tests {
    use super::libsrt_log_level;
    use tracing::level_filters::LevelFilter;

    #[test]
    fn libsrt_logs_warnings_at_default_info() {
        assert_eq!(libsrt_log_level(LevelFilter::INFO), tracing::Level::WARN);
        assert_eq!(libsrt_log_level(LevelFilter::WARN), tracing::Level::WARN);
    }

    #[test]
    fn libsrt_logs_debug_when_tracing_is_debug() {
        assert_eq!(libsrt_log_level(LevelFilter::DEBUG), tracing::Level::DEBUG);
        assert_eq!(libsrt_log_level(LevelFilter::TRACE), tracing::Level::DEBUG);
    }

    #[test]
    fn a_taken_api_port_is_a_bind_error_before_the_server_is_ready() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = taken.local_addr().unwrap();
        assert!(rt.block_on(async { server::api::bind(addr) }).is_err());
        drop(taken);
        assert!(rt.block_on(async { server::api::bind(addr) }).is_ok());
    }
}
