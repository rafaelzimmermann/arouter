//! arouter CLI: `serve` (default) runs the proxy daemon; subcommands
//! inspect config/status. The daemon hot-reloads its registry on
//! SIGHUP, config-file changes, and the discovery interval (E2).
//! `init`, `doctor`, `monitor` land in E5/E6.

use arouter::catalog::Catalog;
use arouter::config::{AutoGrades, Config, KeyStore, TimeoutsConfig};
use arouter::discover;
use arouter::health::{Health, HealthPolicy};
use arouter::metrics::Metrics;
use arouter::proxy;
use arouter::quota;
use arouter::registry::Registry;
use arouter::usage::UsageLog;
use clap::{CommandFactory, Parser, Subcommand};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime};

#[derive(Parser)]
#[command(
    name = "arouter",
    version,
    about = "quota-aware LLM agent router — pick a grade, not a provider"
)]
struct Cli {
    /// Launch the monitor TUI instead of a subcommand
    #[arg(long, global = true)]
    monitor: bool,
    #[command(subcommand)]
    cmd: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Offline ranking diagnostics; stdout only, never activates serving state
    Rank {
        #[command(subcommand)]
        command: RankCommand,
    },
    /// Run the proxy daemon (default when no subcommand is given)
    Serve {
        /// Config path (default ~/.config/arouter/config.toml or $AROUTER_CONFIG)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Override the bind address from config
        #[arg(long)]
        bind: Option<String>,
        /// Include matched credential text in secret detection logs
        #[arg(long)]
        debug: bool,
    },
    /// Monitor TUI (htop-style view of the daemon)
    Monitor {
        /// Daemon base URL (default: the bind from --config, else 127.0.0.1:3929)
        #[arg(long)]
        url: Option<String>,
        /// Config path (used only to resolve the default URL)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Seed config, merge pi models.json, install the systemd user unit
    Init {
        /// Config path to seed (default ~/.config/arouter/config.toml)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Overwrite an existing config with the embedded example
        #[arg(long)]
        force: bool,
        /// Skip copying the binary to ~/.local/bin/arouter
        #[arg(long)]
        no_install_bin: bool,
        /// Skip the systemd user unit
        #[arg(long)]
        no_unit: bool,
        /// pi apiKey for the generated provider entries (default "local")
        #[arg(long)]
        pi_key: Option<String>,
    },
    /// Health checks: config, keys, daemon, upstreams, quota watcher, pi files
    Doctor {
        /// Config path (default ~/.config/arouter/config.toml)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Daemon bind to probe (default: config [server].bind)
        #[arg(long)]
        bind: Option<String>,
    },
    /// Show daemon status (GET /status.json)
    Status {
        #[arg(long)]
        bind: Option<String>,
        /// Config path (used to resolve default bind)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// List models / grades; `--write` persists auto-grades
    Models {
        /// Show the attempt list for a request grade, e.g. "A+" or "A+..A"
        #[arg(long)]
        grade: Option<String>,
        /// Discover upstream models and write grades.auto.toml
        #[arg(long)]
        write: bool,
        /// Config path (where grades.auto.toml lands; default same as serve)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// List configured profiles
    Profiles {
        /// Config path (default ~/.config/arouter/config.toml)
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Generate shell completions
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

#[derive(Subcommand)]
enum RankCommand {
    /// Build a snapshot from a normalized JSON evaluation bundle
    Build { input: PathBuf },
    /// Explain selections and exclusions by recomputing a bundle
    Explain { input: PathBuf },
    /// Compare snapshots recomputed from two validated input bundles
    Diff {
        old_input: PathBuf,
        new_input: PathBuf,
    },
    /// Validate input bundles and atomically publish them as the
    /// activated rankings (`{state_dir}/rankings.auto.json`); the daemon
    /// picks them up on its next reload (SIGHUP / config change)
    Apply {
        /// Config path (for `server.state_dir`)
        #[arg(long)]
        config: Option<PathBuf>,
        /// One validated ranking input bundle per route
        inputs: Vec<PathBuf>,
    },
    /// Restore one or more routes from history snapshots, revalidated
    /// against the CURRENT config (rollback must still pass access and
    /// pricing checks), then published atomically as the activated state
    Rollback {
        /// Config path (for `server.state_dir`)
        #[arg(long)]
        config: Option<PathBuf>,
        /// History snapshot ids (`{state_dir}/ranking-history/<id>.json`)
        snapshot_ids: Vec<String>,
    },
    /// Step 5 (plan §Implementation sequence): compare proposed task-route
    /// decisions against legacy grade routing — agreement, coverage, cost
    /// deltas, refusal diagnostics, and churn vs the active rankings.
    /// Read-only: never publishes, never signals the daemon
    Shadow {
        /// Config path (for `server.state_dir` and identity mappings)
        #[arg(long)]
        config: Option<PathBuf>,
        /// One validated ranking input bundle per route
        inputs: Vec<PathBuf>,
    },
}

/// host[:port] → http://host:port/status.json (http scheme optional)
fn normalize_url(u: &str) -> String {
    let u = u.trim_start_matches("http://");
    format!("http://{u}/status.json")
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let cmd = if cli.monitor {
        Command::Monitor {
            url: None,
            config: None,
        }
    } else {
        cli.cmd.unwrap_or(Command::Serve {
            config: None,
            bind: None,
            debug: false,
        })
    };
    match cmd {
        Command::Rank { command } => {
            let build =
                |path: &std::path::Path| -> anyhow::Result<arouter::ranking::snapshot::Snapshot> {
                    arouter::ops::rank::load(path)?
                        .build()
                        .map_err(anyhow::Error::msg)
                };
            let output = match command {
                RankCommand::Build { input } => serde_json::to_value(build(&input)?)?,
                RankCommand::Explain { input } => {
                    let snapshot = build(&input)?;
                    serde_json::json!({"snapshot_id": snapshot.id().map_err(anyhow::Error::msg)?,
                        "rules": snapshot.rules, "evidence": snapshot.evidence, "inputs": snapshot.inputs, "selection": snapshot.selection})
                }
                RankCommand::Diff {
                    old_input,
                    new_input,
                } => serde_json::to_value(
                    arouter::ranking::snapshot::diff(&build(&old_input)?, &build(&new_input)?)
                        .map_err(anyhow::Error::msg)?,
                )?,
                RankCommand::Apply { config, inputs } => {
                    if inputs.is_empty() {
                        anyhow::bail!("rank apply needs at least one input bundle");
                    }
                    let cfg = arouter::config::Config::load(config.as_deref())?;
                    let state_dir = std::path::PathBuf::from(arouter::config::expand_tilde(
                        &cfg.server.state_dir,
                    ));
                    let snapshots = inputs
                        .iter()
                        .map(|p| build(p))
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    // single-run lock: a weekly timer and a manual apply
                    // must never interleave their add-then-swap sequences
                    let _lock = arouter::ranking::lock::RankingLock::acquire(
                        &arouter::ranking::lock::lock_path(&state_dir),
                    )
                    .map_err(anyhow::Error::msg)?;
                    let published = arouter::ranking::publish::publish(&state_dir, snapshots)
                        .map_err(anyhow::Error::msg)?;
                    serde_json::json!({
                        "published": published.routes,
                        "rankings_path": published.rankings_path.display().to_string(),
                        "history_dir": published.history_dir.display().to_string(),
                        "note": "reload the daemon (SIGHUP or config change) to activate; \
                                  serving only uses these when ranking.task_routes = true",
                    })
                }
                RankCommand::Shadow { config, inputs } => {
                    if inputs.is_empty() {
                        anyhow::bail!("rank shadow needs at least one input bundle");
                    }
                    let cfg = arouter::config::Config::load(config.as_deref())?;
                    let state_dir = std::path::PathBuf::from(arouter::config::expand_tilde(
                        &cfg.server.state_dir,
                    ));
                    let loaded = inputs
                        .iter()
                        .map(|p| arouter::ops::rank::load(p))
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    let report =
                        arouter::ops::rank_shadow::shadow_report(&cfg, &loaded, &state_dir)
                            .map_err(anyhow::Error::msg)?;
                    serde_json::to_value(report)?
                }
                RankCommand::Rollback {
                    config,
                    snapshot_ids,
                } => {
                    if snapshot_ids.is_empty() {
                        anyhow::bail!("rank rollback needs at least one snapshot id");
                    }
                    let cfg = arouter::config::Config::load(config.as_deref())?;
                    let state_dir = std::path::PathBuf::from(arouter::config::expand_tilde(
                        &cfg.server.state_dir,
                    ));
                    let _lock = arouter::ranking::lock::RankingLock::acquire(
                        &arouter::ranking::lock::lock_path(&state_dir),
                    )
                    .map_err(anyhow::Error::msg)?;
                    let history_dir = state_dir.join("ranking-history");
                    let mut snapshots = Vec::new();
                    for id in &snapshot_ids {
                        // ids are hex digests produced by `snapshot.id()`;
                        // reject anything that could traverse paths
                        if id.len() != 64
                            || !id
                                .bytes()
                                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                        {
                            anyhow::bail!(
                                "invalid snapshot id: expected 64 lowercase hex characters"
                            );
                        }
                        let path = history_dir.join(format!("{id}.json"));
                        use std::io::Read;
                        const LIMIT: u64 = 16 * 1024 * 1024;
                        let mut bytes = Vec::new();
                        std::fs::File::open(&path)
                            .and_then(|file| file.take(LIMIT + 1).read_to_end(&mut bytes))
                            .map_err(|_| anyhow::anyhow!("history snapshot unreadable"))?;
                        anyhow::ensure!(
                            bytes.len() as u64 <= LIMIT,
                            "history snapshot exceeds 16 MiB"
                        );
                        let snapshot: arouter::ranking::snapshot::Snapshot =
                            serde_json::from_slice(&bytes).map_err(|_| {
                                anyhow::anyhow!("invalid history snapshot JSON/schema")
                            })?;
                        // rollback must land on the exact recorded snapshot
                        let actual = snapshot.id().map_err(anyhow::Error::msg)?;
                        if actual != *id {
                            anyhow::bail!(
                                "snapshot id mismatch: {id} contains {actual} \
                                 (history file was modified?)"
                            );
                        }
                        snapshots.push(snapshot);
                    }
                    // strict validation against the CURRENT config — rollback
                    // restores ranking data but still passes current access
                    // and pricing checks; a rejected route aborts before any
                    // write instead of silently degrading the active state
                    arouter::ranking::activation::RouteTable::build(&cfg, &snapshots)
                        .map_err(|e| anyhow::anyhow!("rollback rejected: {e}"))?;
                    let published = arouter::ranking::publish::publish(&state_dir, snapshots)
                        .map_err(anyhow::Error::msg)?;
                    serde_json::json!({
                        "rolled_back": published.routes,
                        "rankings_path": published.rankings_path.display().to_string(),
                        "note": "rollback replaces the activated routes; reload the \
                                  daemon (SIGHUP or config change) to activate",
                    })
                }
            };
            println!("{}", serde_json::to_string_pretty(&output)?);
            Ok(())
        }
        Command::Serve {
            config,
            bind,
            debug,
        } => serve(config.as_deref(), bind, debug).await,
        Command::Monitor { url, config } => {
            let url = match url {
                Some(u) => normalize_url(&u),
                None => {
                    // resolve from config bind if a config exists, else default
                    let cfg_path = config.or_else(arouter::config::default_config_path);
                    let bind = Config::load(cfg_path.as_deref())
                        .map(|c| c.server.bind)
                        .unwrap_or_else(|_| "127.0.0.1:3929".into());
                    normalize_url(&bind)
                }
            };
            arouter::monitor::run(url).await
        }
        Command::Init {
            config: init_config,
            force,
            no_install_bin,
            no_unit,
            pi_key,
        } => {
            let out = arouter::init::run(
                init_config.clone(),
                force,
                !no_install_bin,
                !no_unit,
                pi_key.as_deref().unwrap_or("local"),
                include_str!("../config.example.toml"),
            )
            .await?;
            println!("config      {}", out.config.display());
            if let Some(b) = &out.backup {
                println!("backup      {} (models.json before merge)", b.display());
            }
            if let Some(m) = &out.models_json {
                println!("pi models   {} (merged)", m.display());
            }
            if let Some(b) = &out.bin_installed {
                println!("binary      {} (copied)", b.display());
            }
            if let Some(u) = &out.unit {
                println!("systemd     {} (daemon-reload done; `systemctl --user enable --now arouter` to start)", u.display());
            }
            println!("\nrunning doctor…\n");
            let report = arouter::doctor::run(init_config.as_deref(), None).await;
            for (lvl, line) in &report.lines {
                println!("{} {}", lvl.tag(), line);
            }
            if report.overall == arouter::doctor::Level::Fail {
                anyhow::bail!("doctor found failures");
            }
            Ok(())
        }
        Command::Doctor { config, bind } => {
            let report = arouter::doctor::run(config.as_deref(), bind.as_deref()).await;
            for (lvl, line) in &report.lines {
                println!("{} {}", lvl.tag(), line);
            }
            match report.overall {
                arouter::doctor::Level::Fail => anyhow::bail!("doctor: FAIL"),
                arouter::doctor::Level::Warn => {
                    println!("doctor: ok (with warnings)");
                    Ok(())
                }
                arouter::doctor::Level::Ok => {
                    println!("doctor: all good");
                    Ok(())
                }
            }
        }
        Command::Status { bind, config } => status(bind, config.as_deref()).await,
        Command::Models {
            grade,
            write,
            config,
        } => models(grade.as_deref(), write, config.as_deref()).await,
        Command::Profiles { config } => profiles(config.as_deref()).await,
        Command::Completions { shell } => {
            let mut cmd = Cli::command();
            clap_complete::generate(shell, &mut cmd, "arouter", &mut std::io::stdout());
            Ok(())
        }
    }
}

// ─────────────────────────── serve ───────────────────────────

async fn serve(
    config: Option<&std::path::Path>,
    bind_override: Option<String>,
    debug: bool,
) -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "arouter=info,axum=warn,tower=warn".into()),
        )
        .init();

    let cfg = Arc::new(Config::load(config)?);
    let keys = KeyStore::load_default(cfg.server.env_file.as_deref());
    let health = Health::new(HealthPolicy::default());

    // initial runtime: config + (optional) one discovery pass (startup is
    // allowed to be slower; serving must never be without candidates)
    let reloader = Reloader {
        shared: Arc::new(RwLock::new(Arc::new(
            proxy::Runtime::build((*cfg).clone(), &keys).map_err(|e| e.context("startup"))?,
        ))),
        config_path: config.map(|p| p.to_path_buf()),
        state_dir: std::path::PathBuf::from(&cfg.server.state_dir),
        http: proxy::client(&TimeoutsConfig::poll()),
        discovery_interval_secs: cfg.routing.discovery_interval_secs,
    };
    reloader.reload("startup").await;
    let runtime = reloader.shared.read().unwrap().clone();
    let registry = runtime.registry.clone();
    // pollers (quota engine, discovery, mtime watch) bind the STARTUP
    // config; serving state hot-reloads via the snapshot swap

    let usage = Arc::new(UsageLog::open(&cfg.server.state_dir)?);
    let tokens = Arc::new(arouter::tokens::TokenStore::open(&cfg.server.state_dir)?);
    let metrics = Arc::new(Metrics::new());
    let bind = bind_override.unwrap_or_else(|| cfg.server.bind.clone());

    // E3b: native quota intake — the router asks its upstreams directly
    // (openrouter /auth/key by default, z.ai monitor opt-in, headers
    // harvested from proxied responses, manual windows). The external
    // command stays as a legacy escape hatch, never the default.
    let quota = quota::QuotaWatcher::new(quota::QuotaState::default());
    // Freshness must track the poll interval, not a fixed 300s: with the
    // 900s default a healthy snapshot would spend 2/3 of each interval
    // penalized as stale (review checkpoint).
    quota.set_stale_after(quota::STALE_AFTER_SECS.max(cfg.quota.poll_secs.saturating_mul(2)));
    // native/manual quota pollers are STARTUP-bound (review F6 note);
    // the runtime snapshot carries the source maps for serving.
    {
        let now = quota::unix_now();
        let manual = arouter::quotaeng::manual_map(&cfg.quota.manual);
        let mut engine_sources = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for m in &registry.models {
            let prefix = m.id.split('/').next().unwrap_or(&m.id).to_string();
            if !seen.insert(prefix.clone()) {
                continue;
            }
            let explicit = cfg.quota.sources.get(&prefix).map(|s| s.as_str());
            if explicit.is_some_and(|s| s == "command" || s.starts_with("command:")) {
                continue; // legacy path, handled globally below
            }
            let kind = arouter::quotaeng::resolve(
                explicit,
                &m.base_url,
                manual.get(&prefix).map(|v| v.as_slice()),
            );
            if matches!(
                kind,
                arouter::quotaeng::SourceKind::Native(_) | arouter::quotaeng::SourceKind::Manual(_)
            ) {
                engine_sources.push(arouter::quotaeng::ProviderSource {
                    prefix,
                    kind,
                    base_url: m.base_url.clone(),
                    api_key: m.api_key.clone(),
                });
            }
        }
        if !engine_sources.is_empty() {
            if cfg.quota.poll_secs > 0 {
                let (w, http) = (quota.clone(), proxy::client(&TimeoutsConfig::poll()));
                let secs = cfg.quota.poll_secs;
                tracing::info!(
                    "quota engine: {} native/manual source(s), poll every {secs}s",
                    engine_sources.len()
                );
                tokio::spawn(async move {
                    arouter::quotaeng::run_engine(w, http, engine_sources, secs).await
                });
            } else {
                // polling disabled: apply manual windows once so the
                // monitor still shows them
                for s in &engine_sources {
                    if let arouter::quotaeng::SourceKind::Manual(specs) = &s.kind {
                        let w = arouter::quotaeng::manual_windows(specs, now);
                        quota.apply(&s.prefix, w, now);
                    }
                }
            }
        }
        // legacy escape hatch: whole snapshots from an external command
        if let Some(cmd) = cfg
            .quota
            .command
            .clone()
            .filter(|c| !c.trim().is_empty())
            .filter(|_| cfg.quota.poll_secs > 0)
        {
            let interval = std::time::Duration::from_secs(cfg.quota.poll_secs);
            let w = quota.clone();
            tracing::info!(
                "quota watcher (legacy command): {cmd:?} every {}s",
                interval.as_secs()
            );
            tokio::spawn(async move {
                quota::run_watcher(w, &cmd, interval).await;
            });
        }
    }

    // E8: local-engine watcher (ollama /api/ps, llama.cpp /slots) and
    // warm-cache stickiness for the local pool.
    let local = std::sync::Arc::new(arouter::localeng::LocalEngines::default());
    let sticky = std::sync::Arc::new(arouter::localeng::StickyMap::new(
        cfg.routing.sticky_local_secs,
    ));
    if cfg.local_engines.poll_secs > 0 && !cfg.local_engines.engines.is_empty() {
        let urls: Vec<(String, Option<String>)> = cfg
            .local_engines
            .engines
            .iter()
            .map(|e| (e.url.clone(), e.kind.clone()))
            .collect();
        let interval = std::time::Duration::from_secs(cfg.local_engines.poll_secs);
        let (w, http) = (local.clone(), proxy::client(&TimeoutsConfig::poll()));
        tokio::spawn(async move {
            arouter::localeng::run_watcher(w, http, urls, interval).await;
        });
        tracing::info!(
            "local engines: polling {} engine(s) every {}s",
            cfg.local_engines.engines.len(),
            cfg.local_engines.poll_secs
        );
    }

    // E10a: web shell state. Admin credentials live in state_dir/admin.toml;
    // sessions themselves remain in memory.
    let web = std::sync::Arc::new(arouter::web::Web::new(
        &cfg.web,
        std::path::Path::new(&cfg.server.state_dir),
    ));

    let state = proxy::AppState {
        debug_secret_logs: debug,
        runtime: reloader.shared.clone(),
        usage: usage.clone(),
        metrics: metrics.clone(),
        health: health.clone(),
        quota,
        local,
        sticky,
        http: proxy::client(&cfg.timeouts),
        started: Instant::now(),
        web: web.clone(),
        tokens,
        overlay_dir: std::path::PathBuf::from(&cfg.server.state_dir),
        keys: Arc::new(keys.clone()),
    };

    // Token spend is debounced (review §4.3): stream finishes mark the
    // store dirty; this timer publishes one batched TOML write + fsync.
    {
        let tokens = state.tokens.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                tokens.flush();
            }
        });
    }

    // E10c: replay persisted quota overrides (unexpired ones only — a
    // stale override never dominates fresher native data), then keep
    // expiring them in the background.
    {
        let (overlay, _) =
            arouter::overlay::Overlay::load(std::path::Path::new(&cfg.server.state_dir));
        overlay.apply_quota_overrides(&state.quota, arouter::quota::unix_now());
    }
    {
        let quota = state.quota.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                for panel in quota.expire_manual(arouter::quota::unix_now()) {
                    tracing::info!(panel, "quota override expired — windows now stale");
                }
            }
        });
    }

    let listener = tokio::net::TcpListener::bind(&bind).await?;
    print_banner(&bind, registry.models.len());
    if cfg.web.enabled {
        if web.setup_locked() {
            println!(
                "web: admin credentials unreadable — fix {} and restart",
                arouter::admin::path_for(std::path::Path::new(&cfg.server.state_dir)).display()
            );
        } else if web.setup_required() {
            // any first visitor can create the admin: say so loudly
            println!(
                "web: no admin configured — first visitor can create one at {}",
                arouter::web::web_url(&bind)
            );
        } else if let Some(user) = web.admin_username() {
            println!(
                "web: admin {user:?} configured — sign in at {}",
                arouter::web::web_url(&bind)
            );
        }
    }
    tracing::info!(
        "arouter v{} listening on http://{bind} ({} models, {} profiles, {} callers, auth required: {})",
        env!("CARGO_PKG_VERSION"),
        registry.models.len(),
        registry.profiles.len(),
        runtime.callers.len(),
        cfg.auth.require
    );
    for pool in arouter::config::POOLS {
        let per_pool: Vec<&arouter::registry::Model> = registry
            .models
            .iter()
            .filter(|m| m.pools.iter().any(|p| p.as_str() == pool))
            .collect();
        if !per_pool.is_empty() {
            let mut grades: Vec<String> = per_pool
                .iter()
                .map(|m| registry.ladder.token(m.grade_rank).to_string())
                .collect();
            grades.sort();
            grades.dedup();
            tracing::info!(
                "  pool {pool}: {} models (grades: {})",
                per_pool.len(),
                grades.join(", ")
            );
        }
    }
    drop(registry);

    let reload_task = tokio::spawn(reload_loop(reloader));
    let app = proxy::router(state);
    // connect info feeds the login throttle's per-peer key
    let server = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown_signal());
    tokio::select! {
        r = server => r?,
        _ = reload_task => {},
    }
    tracing::info!("shut down cleanly");
    Ok(())
}

/// Startup banner: ANSI-shadow wordmark + boot summary, printed once the
/// listener is bound (plain text — stays clean in journald/pipes).
fn print_banner(bind: &str, models: usize) {
    println!(
        r" █████╗ ██████╗  ██████╗ ██╗   ██╗████████╗███████╗██████╗ 
██╔══██╗██╔══██╗██╔═══██╗██║   ██║╚══██╔══╝██╔════╝██╔══██╗
███████║██████╔╝██║   ██║██║   ██║   ██║   █████╗  ██████╔╝
██╔══██║██╔══██╗██║   ██║██║   ██║   ██║   ██╔══╝  ██╔══██╗
██║  ██║██║  ██║╚██████╔╝╚██████╔╝   ██║   ███████╗██║  ██║
╚═╝  ╚═╝╚═╝  ╚═╝ ╚═════╝  ╚═════╝    ╚═╝   ╚══════╝╚═╝  ╚═╝
pick a grade, not a provider · v{v}
listening http://{bind} · {models} models",
        v = env!("CARGO_PKG_VERSION"),
        bind = bind,
        models = models,
    );
}

/// Rebuilds the registry from disk + discovery and swaps it in place.
/// On any failure the previous registry keeps serving.
struct Reloader {
    /// Whole immutable snapshot — swapped atomically (review F6)
    shared: Arc<RwLock<Arc<proxy::Runtime>>>,
    config_path: Option<PathBuf>,
    /// E10c: where `web.toml` lives — applied after the discovery
    /// merge on every reload and watched for mtime changes.
    state_dir: PathBuf,
    http: reqwest::Client,
    discovery_interval_secs: u64,
}

impl Reloader {
    async fn reload(&self, why: &str) -> bool {
        let cfg = match Config::load(self.config_path.as_deref()) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("reload ({why}) — config invalid, keeping old registry: {e}");
                return false;
            }
        };
        let keys = KeyStore::load_default(cfg.server.env_file.as_deref());
        let auto = AutoGrades::load(self.config_path.as_deref());
        let ladder = cfg.grades.ladder();
        let catalog = match Catalog::embedded(&ladder) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("reload ({why}) — embedded catalog invalid: {e}");
                return false;
            }
        };
        // discovery_interval_secs = 0 disables discovery entirely —
        // including the startup/SIGHUP pass (docs/grading.md: "0 = off").
        let discovered = if self.discovery_interval_secs > 0 {
            discover::discover(&self.http, &keys, &cfg.models).await
        } else {
            Vec::new()
        };
        let merged = discover::merge_discovered(&cfg, &discovered, &auto, &catalog);
        // E10c: the overlay is applied INSIDE build_with_overlay — manual
        // config > overlay > discovered, merged per field (see overlay.rs).
        // Rejected entries surface in /status.json; the rest still applies.
        let (overlay, load_errors) = arouter::overlay::Overlay::load(&self.state_dir);
        // review F6: registry + callers + budgets + policy swap as ONE
        // immutable snapshot — a request in flight keeps its generation
        match proxy::Runtime::build_with_overlay(merged, &keys, &overlay, load_errors) {
            Ok(rt) => {
                let n = rt.registry.models.len();
                let manual = rt
                    .cfg
                    .models
                    .iter()
                    .filter(|m| m.provenance.is_empty())
                    .count();
                *self.shared.write().unwrap() = Arc::new(rt);
                if discovered.is_empty() {
                    tracing::info!("runtime reloaded ({why}): {n} models (no new upstream models)");
                } else {
                    tracing::info!(
                        "runtime reloaded ({why}): {n} models (+{new} discovered, {manual} manual)",
                        new = discovered.len(),
                    );
                }
                true
            }
            Err(e) => {
                tracing::error!("reload ({why}) — invalid, keeping old runtime: {e}");
                false
            }
        }
    }
}

/// Triggers: SIGHUP (always), config file mtime change, discovery
/// interval. All run the same full reload — cheap and idempotent.
async fn reload_loop(r: Reloader) {
    let r = Arc::new(r);
    #[cfg(unix)]
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .expect("install SIGHUP handler");
    let mut last_mtime = file_mtime(&r.config_path);
    // E10c: web.toml (overlay) is watched like the config — the web
    // write endpoints also rebuild immediately, this catches hand
    // edits and races
    let mut last_overlay_mtime = file_mtime(&Some(arouter::overlay::path_for(&r.state_dir)));
    // single 5s heartbeat: config-mtime + overlay-mtime + discovery
    // schedule. The bind address is fixed at startup; everything else
    // hot-reloads.
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let discovery = if r.discovery_interval_secs > 0 {
        Some(tokio::time::interval(Duration::from_secs(
            r.discovery_interval_secs.max(5),
        )))
    } else {
        None
    };
    let mut discovery = discovery;
    loop {
        #[cfg(unix)]
        {
            tokio::select! {
                _ = sighup.recv() => {
                    tracing::info!("SIGHUP: reloading registry");
                    r.reload("SIGHUP").await;
                    last_mtime = file_mtime(&r.config_path);
                }
                _ = tick.tick() => {
                    let m = file_mtime(&r.config_path);
                    if m != last_mtime {
                        last_mtime = m;
                        r.reload("config changed").await;
                    }
                    let om = file_mtime(&Some(arouter::overlay::path_for(&r.state_dir)));
                    if om != last_overlay_mtime {
                        last_overlay_mtime = om;
                        r.reload("overlay changed").await;
                    }
                }
                _ = async { discovery.as_mut().expect("checked Some").tick().await }, if discovery.is_some() => {
                    r.reload("discovery poll").await;
                }
            }
        }
        #[cfg(not(unix))]
        {
            tick.tick().await;
            let m = file_mtime(&r.config_path);
            if m != last_mtime {
                last_mtime = m;
                r.reload("config changed").await;
            }
            let om = file_mtime(&Some(arouter::overlay::path_for(&r.state_dir)));
            if om != last_overlay_mtime {
                last_overlay_mtime = om;
                r.reload("overlay changed").await;
            }
        }
    }
}

fn file_mtime(path: &Option<PathBuf>) -> Option<SystemTime> {
    path.as_ref()
        .and_then(|p| std::fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("install ctrl-c handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler")
            .recv()
            .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}

// ─────────────────────────── read-only subcommands ───────────────────────────

async fn status(bind: Option<String>, config: Option<&std::path::Path>) -> anyhow::Result<()> {
    let bind = match bind {
        Some(b) => b,
        None => Config::load(config)?.server.bind,
    };
    let resp = reqwest::get(format!("http://{bind}/status.json")).await?;
    let json: serde_json::Value = resp.json().await?;
    println!("{}", serde_json::to_string_pretty(&json)?);
    Ok(())
}

/// Config + discovery + auto-grading, without touching the daemon —
/// what `arouter models` shows and what `serve` starts from.
async fn local_registry(config: Option<&std::path::Path>) -> anyhow::Result<(Config, Registry)> {
    let cfg = Config::load(config)?;
    let keys = KeyStore::load_default(cfg.server.env_file.as_deref());
    let auto = AutoGrades::load(config);
    let ladder = cfg.grades.ladder();
    let catalog = Catalog::embedded(&ladder)?;
    let discovered =
        discover::discover(&proxy::client(&TimeoutsConfig::poll()), &keys, &cfg.models).await;
    let merged = discover::merge_discovered(&cfg, &discovered, &auto, &catalog);
    let reg = Registry::from_config(&merged, &keys)?;
    Ok((cfg, reg))
}

async fn models(
    grade: Option<&str>,
    write: bool,
    config: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let cfg = Config::load(config)?;
    let keys = KeyStore::load_default(cfg.server.env_file.as_deref());
    let auto = AutoGrades::load(config);
    let ladder = cfg.grades.ladder();
    let catalog = Catalog::embedded(&ladder)?;
    let discovered =
        discover::discover(&proxy::client(&TimeoutsConfig::poll()), &keys, &cfg.models).await;
    let merged = discover::merge_discovered(&cfg, &discovered, &auto, &catalog);
    let reg = Registry::from_config(&merged, &keys)?;

    if write {
        let ag = discover::auto_grades_from(&merged.models, catalog.version);
        let path = ag.write(config)?;
        println!(
            "wrote {}: {} entries (regenerate any time; delete to fall back to catalog/heuristic)",
            path.display(),
            ag.models.len()
        );
    }

    if !discovered.is_empty() {
        println!("discovered on upstreams ({}):", discovered.len());
        for m in &discovered {
            let mc = merged.models.iter().find(|m2| m2.id == m.id);
            let (g, prov, why) = match mc {
                Some(mc) => (
                    mc.grade.clone(),
                    mc.provenance.clone(),
                    mc.rationale.clone(),
                ),
                None => ("?".into(), "?".into(), String::new()),
            };
            println!("  {:<38} {:>3}  {:<9} {why}", m.id, g, prov);
        }
    }

    match grade {
        Some(g) => {
            let req = reg.ladder.parse_request(g).ok_or_else(|| {
                anyhow::anyhow!("unknown grade {g:?}; valid: {}", reg.ladder.list())
            })?;
            for pool in arouter::config::POOLS {
                let list = reg.attempt_list("default", pool, &req);
                if list.is_empty() {
                    continue;
                }
                println!("attempt order for {g:?} in pool {pool}:");
                for (i, m) in list.iter().enumerate() {
                    println!(
                        "  {}. {:<34} grade {}  weight {}  {}",
                        i + 1,
                        m.id,
                        reg.ladder.token(m.grade_rank),
                        m.weight,
                        if m.blended_cost > 0.0 {
                            format!("${:.2}/Mtok blended", m.blended_cost)
                        } else {
                            "-".into()
                        }
                    );
                }
            }
        }
        None => {
            println!("models ({}):", reg.models.len());
            for pool in arouter::config::POOLS {
                for rank in 0..reg.ladder.grades.len() {
                    let ids: Vec<String> = reg
                        .models
                        .iter()
                        .filter(|m| {
                            m.grade_rank == rank && m.pools.iter().any(|p| p.as_str() == pool)
                        })
                        .map(|m| {
                            if m.provenance == "manual" {
                                m.id.clone()
                            } else {
                                format!("{} [{}]", m.id, m.provenance)
                            }
                        })
                        .collect();
                    if !ids.is_empty() {
                        println!(
                            "  [{pool}] {:>2}: {}",
                            reg.ladder.token(rank),
                            ids.join(", ")
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

async fn profiles(config: Option<&std::path::Path>) -> anyhow::Result<()> {
    let (cfg, reg) = local_registry(config).await?;
    if cfg.profiles.is_empty() {
        println!("no profiles configured — add [profiles.<name>] sections (see docs/profiles.md)");
        return Ok(());
    }
    for (name, p) in &cfg.profiles {
        let eff = &reg.profiles[name];
        let vis = if !eff.include.is_empty() {
            format!("include {}", eff.include.join(","))
        } else if !eff.exclude.is_empty() {
            format!("exclude {}", eff.exclude.join(","))
        } else {
            "all models".into()
        };
        println!(
            "{} — {} [{vis}]",
            name,
            if p.description.is_empty() {
                "-"
            } else {
                &p.description
            }
        );
    }
    Ok(())
}
