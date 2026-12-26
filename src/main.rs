mod config;
mod engine;
mod log_parser;
mod metrics;
mod models;
mod proxy;
mod telemetry;
mod tray;

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use config::{ctx_to_tokens, sync_pi_models_json, Config, KvMode};
use engine::{DaemonCore, DownloadState, EngineState, StatusSnapshot};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::net::TcpListener;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "llmctl",
    version,
    about = "LLMControl macOS daemon & CLI for Fermion models"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Run resident daemon with macOS Menu Bar icon (default when launched from .app)
    Daemon,
    /// List all available Fermion models and whether they are downloaded locally
    Models,
    /// Download a Fermion model using official SHA-256 verification
    Pull { model: String },
    /// Start a Fermion model via daemon (auto-starts daemon and pulls model if missing)
    Up {
        model: Option<String>,
        #[arg(long)]
        ctx: Option<String>,
        #[arg(long)]
        kv: Option<KvMode>,
        #[arg(long)]
        effort: Option<String>,
        #[arg(long)]
        no_pull: bool,
    },
    /// Unload active model from RAM (keeps lightweight daemon running)
    Down,
    /// Stop active model and quit daemon cleanly
    Quit,
    /// Switch active Fermion model without changing proxy address
    Switch {
        model: String,
        #[arg(long)]
        no_pull: bool,
    },
    /// Show concise status summary
    Status,
    /// Open web dashboard in default browser
    Dashboard,
    /// Print buffered engine logs or follow live stream
    Logs {
        #[arg(short = 'f', long)]
        follow: bool,
    },
    /// Check environment health and conflicts
    Doctor,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Commands::Daemon) {
        Commands::Daemon => run_daemon(),
        Commands::Models => cli_models(),
        Commands::Pull { model } => cli_pull(model),
        Commands::Up {
            model,
            ctx,
            kv,
            effort,
            no_pull,
        } => cli_up(model, ctx, kv, effort, !no_pull),
        Commands::Down => cli_down(),
        Commands::Quit => cli_quit(),
        Commands::Switch { model, no_pull } => cli_switch(model, !no_pull),
        Commands::Status => cli_status(),
        Commands::Dashboard => cli_dashboard(),
        Commands::Logs { follow } => cli_logs(follow),
        Commands::Doctor => cli_doctor(),
    }
}

fn cli_runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .context("failed to start CLI runtime")
}

fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(3))
        .build()
        .context("failed to build HTTP client")
}

fn run_daemon() -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("llmctl=info")
        .with_target(false)
        .try_init();

    let cfg = Config::load_or_create()?;
    if let Ok(tokens) = ctx_to_tokens(&cfg.ctx) {
        if let Ok(pi_path) = Config::pi_models_path() {
            let _ = sync_pi_models_json(&pi_path, tokens, cfg.proxy_port);
        }
    }

    let bind_addr = format!("127.0.0.1:{}", cfg.proxy_port);
    let listener_check = std::net::TcpStream::connect_timeout(
        &bind_addr.parse().expect("valid loopback addr"),
        Duration::from_millis(200),
    );
    if listener_check.is_ok() {
        eprintln!("LLMControl daemon is already listening on http://{bind_addr}");
        let _ = Command::new("open").arg(cfg.admin_url()).spawn();
        return Ok(());
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("failed to build tokio runtime")?;
    let rt_handle = rt.handle().clone();

    let core = DaemonCore::new(cfg.clone())?;
    core.log_daemon(&format!(
        "Starting LLMControl (fermion) daemon on http://127.0.0.1:{} (internal:{})",
        cfg.proxy_port, cfg.fermion_port
    ));

    let server_core = Arc::clone(&core);
    let signal_core = Arc::clone(&core);
    let monitor_core = Arc::clone(&core);

    std::thread::Builder::new()
        .name("llmctl-runtime".to_string())
        .spawn(move || {
            rt.block_on(async move {
                monitor_core.spawn_monitor_task();

                tokio::spawn(async move {
                    #[cfg(unix)]
                    {
                        use tokio::signal::unix::{signal, SignalKind};
                        let mut sigterm = signal(SignalKind::terminate()).ok();
                        tokio::select! {
                            _ = tokio::signal::ctrl_c() => {}
                            _ = async {
                                if let Some(ref mut s) = sigterm {
                                    s.recv().await;
                                } else {
                                    std::future::pending::<()>().await;
                                }
                            } => {}
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = tokio::signal::ctrl_c().await;
                    }
                    signal_core.log_daemon("Termination signal received — shutting down");
                    signal_core.cancel_download().await;
                    signal_core.stop_engine().await;
                    signal_core.request_tray_quit().await;
                });

                let app = proxy::build_router(server_core);
                let listener = match tokio::net::TcpListener::bind(&bind_addr).await {
                    Ok(l) => l,
                    Err(e) => {
                        eprintln!("failed to bind {bind_addr}: {e}");
                        std::process::exit(1);
                    }
                };
                if let Err(e) = axum::serve(listener, app).await {
                    eprintln!("server error: {e}");
                }
            });
        })
        .context("failed to spawn daemon runtime thread")?;

    tray::run_tray_loop(core, rt_handle)
}

async fn daemon_is_up(client: &reqwest::Client, cfg: &Config) -> bool {
    let url = format!("{}/admin/api/status", cfg.proxy_base_url());
    client
        .get(url)
        .timeout(Duration::from_secs(1))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false)
}

async fn ensure_daemon_running(client: &reqwest::Client, cfg: &Config) -> Result<()> {
    if daemon_is_up(client, cfg).await {
        return Ok(());
    }
    let exe = std::env::current_exe().context("cannot determine llmctl executable path")?;
    Command::new(exe)
        .arg("daemon")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("failed to launch llmctl daemon")?;

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if daemon_is_up(client, cfg).await {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Err(anyhow!(
        "daemon did not start listening on {} within 8s",
        cfg.proxy_base_url()
    ))
}

fn cli_models() -> Result<()> {
    let cfg = Config::load_or_create()?;
    let bin = cfg.resolved_fermion_bin()?;
    let cat = models::fetch_catalog(&bin)?;

    println!("LANGUAGE MODELS (fermion serve):");
    for m in &cat.llm {
        let mark = if m.installed { "✓" } else { " " };
        let def = if m.default { " [default]" } else { "" };
        println!(
            "  [{mark}] {:<18} {} ({}){def}",
            m.primary_alias(),
            m.name,
            m.model
        );
        if !m.summary.is_empty() {
            println!("      {}", m.summary);
        }
    }

    println!("\nSPEECH MODELS (fermion serve — /v1/audio/transcriptions):");
    for m in &cat.speech {
        let mark = if m.installed { "✓" } else { " " };
        let size = m
            .download_bytes
            .map(|b| format!("{:.0} MB", b as f64 / 1_000_000.0))
            .unwrap_or_else(|| "—".to_string());
        println!(
            "  [{mark}] {:<18} {:<20} {:>7}  ({})",
            m.primary_alias(),
            m.name,
            size,
            m.model
        );
    }

    if let Some(sup) = &cat.speech_support {
        let state = if sup.available {
            "ready"
        } else {
            "unavailable"
        };
        println!(
            "\nSpeech runtime: {state} ({})",
            sup.this_platform.as_deref().unwrap_or("?")
        );
    }
    println!("\nСкачать модель: llmctl pull <alias>  |  Запустить: llmctl up <alias>");
    Ok(())
}

fn cli_pull(model: String) -> Result<()> {
    let cfg = Config::load_or_create()?;
    let rt = cli_runtime()?;
    rt.block_on(async {
        let client = http_client()?;
        ensure_daemon_running(&client, &cfg).await?;

        println!("Запуск загрузки модели '{model}'…");
        let resp = client
            .post(format!("{}/admin/api/models/pull", cfg.proxy_base_url()))
            .timeout(Duration::from_secs(3600))
            .json(&json!({ "model": model, "async": false }))
            .send()
            .await?;
        let val: Value = resp.json().await?;
        if val.get("ok").and_then(Value::as_bool) == Some(true) {
            println!("Модель '{model}' готова к запуску (llmctl up {model}).");
            Ok(())
        } else {
            Err(anyhow!(
                "{}",
                val["error"].as_str().unwrap_or("download failed")
            ))
        }
    })
}

fn cli_up(
    model: Option<String>,
    ctx: Option<String>,
    kv: Option<KvMode>,
    effort: Option<String>,
    auto_pull: bool,
) -> Result<()> {
    let cfg = Config::load_or_create()?;
    let rt = cli_runtime()?;
    rt.block_on(async {
        let client = http_client()?;
        ensure_daemon_running(&client, &cfg).await?;

        let mut payload = serde_json::Map::new();
        if let Some(m) = model {
            payload.insert("model".into(), json!(m));
        }
        if let Some(c) = ctx {
            payload.insert("ctx".into(), json!(c));
        }
        if let Some(k) = kv {
            payload.insert("kv_mode".into(), json!(k));
        }
        if let Some(e) = effort {
            payload.insert("effort".into(), json!(e));
        }
        payload.insert("auto_pull".into(), json!(auto_pull));

        let resp = client
            .post(format!("{}/admin/api/engine/start", cfg.proxy_base_url()))
            .timeout(Duration::from_secs(3600))
            .json(&Value::Object(payload))
            .send()
            .await?;
        let val: Value = resp.json().await?;
        if val.get("ok").and_then(Value::as_bool) == Some(true) {
            println!(
                "Запущена {} (внутренний порт {}, прокси {})",
                val["model"].as_str().unwrap_or("?"),
                val["port"],
                cfg.proxy_base_url()
            );
            Ok(())
        } else {
            Err(anyhow!(
                "{}",
                val["error"].as_str().unwrap_or("unknown error")
            ))
        }
    })
}

fn cli_down() -> Result<()> {
    let cfg = Config::load_or_create()?;
    let rt = cli_runtime()?;
    rt.block_on(async {
        let client = http_client()?;
        let resp = client
            .post(format!("{}/admin/api/engine/stop", cfg.proxy_base_url()))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .context("daemon is not reachable")?;
        if resp.status().is_success() {
            println!("Модель выгружена из RAM (демон продолжает работу).");
            Ok(())
        } else {
            Err(anyhow!("failed to unload model: {}", resp.status()))
        }
    })
}

fn cli_quit() -> Result<()> {
    let cfg = Config::load_or_create()?;
    let rt = cli_runtime()?;
    rt.block_on(async {
        let client = http_client()?;
        let resp = client
            .post(format!("{}/admin/api/quit", cfg.proxy_base_url()))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .context("daemon is not reachable")?;
        if resp.status().is_success() {
            println!("LLMControl завершает работу.");
            Ok(())
        } else {
            Err(anyhow!("failed to quit daemon: {}", resp.status()))
        }
    })
}

fn cli_switch(model: String, auto_pull: bool) -> Result<()> {
    let cfg = Config::load_or_create()?;
    let rt = cli_runtime()?;
    rt.block_on(async {
        let client = http_client()?;
        ensure_daemon_running(&client, &cfg).await?;
        let resp = client
            .post(format!("{}/admin/api/engine/switch", cfg.proxy_base_url()))
            .timeout(Duration::from_secs(3600))
            .json(&json!({ "model": model, "auto_pull": auto_pull }))
            .send()
            .await?;
        let val: Value = resp.json().await?;
        if val.get("ok").and_then(Value::as_bool) == Some(true) {
            println!(
                "Активная модель переключена на {} ({}/v1).",
                val["model"].as_str().unwrap_or(&model),
                cfg.proxy_base_url()
            );
            Ok(())
        } else {
            Err(anyhow!(
                "{}",
                val["error"].as_str().unwrap_or("switch failed")
            ))
        }
    })
}

fn cli_status() -> Result<()> {
    let cfg = Config::load_or_create()?;
    let rt = cli_runtime()?;
    rt.block_on(async {
        let client = http_client()?;
        let resp = client
            .get(format!("{}/admin/api/status", cfg.proxy_base_url()))
            .timeout(Duration::from_secs(3))
            .send()
            .await
            .context("LLMControl daemon is not running")?;
        let snap: StatusSnapshot = resp.json().await?;

        let state_str = match snap.engine {
            EngineState::Running {
                display_name,
                pid,
                port,
                ..
            } => format!("Running ({display_name}, pid={pid}, internal=:{port})"),
            EngineState::Loading { display_name, .. } => format!("Loading ({display_name})"),
            EngineState::Unloaded => "Unloaded".to_string(),
            EngineState::Error { message } => format!("Error: {message}"),
        };

        let daemon_mb = snap.daemon_footprint_bytes as f64 / 1_048_576.0;
        let engine_gb = snap
            .engine_footprint_bytes
            .map(|b| format!("{:.2} GB", b as f64 / 1_073_741_824.0))
            .unwrap_or_else(|| "—".to_string());
        let free_pct = snap
            .memory_pressure
            .map(|m| format!("{}%", m.free_pct))
            .unwrap_or_else(|| "—".to_string());
        let avg_tps = snap
            .metrics
            .avg_tok_per_sec
            .map(|v| format!("{v:.1} tok/s"))
            .unwrap_or_else(|| "—".to_string());
        let installed_cnt = snap.catalog.all_models().filter(|m| m.installed).count();
        let total_cnt = snap.catalog.all_models().count();

        println!("LLMControl  : {} (fermion only)", cfg.proxy_base_url());
        println!("State       : {state_str}");
        if let DownloadState::Downloading {
            display_name,
            last_line,
            ..
        } = snap.download
        {
            println!("Download    : {display_name} — {last_line}");
        }
        println!(
            "Models      : {installed_cnt}/{total_cnt} installed (default: {})",
            snap.config.default_model
        );
        println!("Daemon RAM  : {daemon_mb:.1} MB (phys_footprint)");
        println!("Engine RAM  : {engine_gb} | macOS free: {free_pct}");
        println!(
            "Context/KV  : {} / {} | Effort: {} | Idle unload: {}m",
            snap.config.ctx,
            snap.config.kv_mode,
            snap.config.effort.as_deref().unwrap_or("default"),
            snap.config.idle_timeout_mins
        );
        println!(
            "Requests    : {} (active: {}) | Avg speed: {avg_tps} | Cache eff: {:.1}%",
            snap.metrics.total_requests,
            snap.metrics.active_requests,
            snap.metrics.cache_efficiency_pct
        );
        if let Some(load) = snap.metrics.load_info {
            println!(
                "Last load   : {} phys={:.2} GB res={:.2} GB KV={} ({:.1} MB) ctx={} in {:.2}s",
                load.model,
                load.phys_gb,
                load.res_gb,
                load.kv_mode,
                load.kv_mb,
                load.ctx,
                load.load_time_s
            );
        }
        Ok(())
    })
}

fn cli_dashboard() -> Result<()> {
    let cfg = Config::load_or_create()?;
    Command::new("open")
        .arg(cfg.admin_url())
        .status()
        .context("failed to invoke open")?;
    Ok(())
}

fn cli_logs(follow: bool) -> Result<()> {
    let cfg = Config::load_or_create()?;
    let rt = cli_runtime()?;
    rt.block_on(async {
        let client = http_client()?;
        let url = format!("{}/admin/api/logs", cfg.proxy_base_url());
        let resp = client
            .get(url)
            .send()
            .await
            .context("LLMControl daemon is not reachable")?;
        if !follow {
            let mut out = String::new();
            let _ = tokio::time::timeout(Duration::from_millis(600), async {
                let mut stream = resp.bytes_stream();
                while let Some(Ok(bytes)) = stream.next().await {
                    out.push_str(&String::from_utf8_lossy(&bytes));
                    if out.len() > 256 * 1024 {
                        break;
                    }
                }
            })
            .await;
            for line in out.lines() {
                if let Some(data) = line.strip_prefix("data:") {
                    println!("{}", data.trim_start());
                }
            }
            return Ok(());
        }

        let mut stream = resp.bytes_stream();
        let mut tail = String::new();
        while let Some(item) = stream.next().await {
            let bytes = item?;
            tail.push_str(&String::from_utf8_lossy(&bytes));
            while let Some(idx) = tail.find('\n') {
                let line = tail[..idx].trim_end().to_string();
                tail.drain(..=idx);
                if let Some(data) = line.strip_prefix("data:") {
                    println!("{}", data.trim_start());
                }
            }
        }
        Ok(())
    })
}

fn check_port_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

fn cli_doctor() -> Result<()> {
    let cfg = Config::load_or_create()?;
    let mut all_ok = true;

    let mac_ver = Command::new("sw_vers")
        .arg("-productVersion")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let major: u32 = mac_ver
        .split('.')
        .next()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if major >= 26 {
        println!("[OK] macOS {mac_ver}");
    } else {
        println!("[WARN] macOS {mac_ver} (ожидается >= 26)");
        all_ok = false;
    }

    let fermion_bin = cfg.resolved_fermion_bin()?;
    if fermion_bin.exists() {
        println!("[OK] fermion-venv: {}", fermion_bin.display());
        match models::fetch_catalog(&fermion_bin) {
            Ok(cat) => {
                let total = cat.all_models().count();
                let installed = cat.all_models().filter(|m| m.installed).count();
                println!(
                    "[OK] Каталог fermion: {installed}/{total} моделей установлено ({} LLM, {} Speech)",
                    cat.llm.len(),
                    cat.speech.len()
                );
            }
            Err(e) => {
                println!("[FAIL] Не удалось прочитать `fermion models --json`: {e}");
                all_ok = false;
            }
        }
    } else {
        println!("[FAIL] fermion не найден: {}", fermion_bin.display());
        all_ok = false;
    }

    let pi_path = Config::pi_models_path()?;
    if pi_path.exists() {
        match std::fs::read_to_string(&pi_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        {
            Some(val) => {
                let expected = format!("http://127.0.0.1:{}/v1", cfg.proxy_port);
                let f_url = val["providers"]["fermion"]["baseUrl"]
                    .as_str()
                    .unwrap_or("");
                if f_url == expected {
                    println!("[OK] Pi models.json: fermion -> {expected}");
                } else {
                    println!("[WARN] Pi models.json: fermion='{f_url}' (ожидается {expected})");
                }
            }
            None => {
                println!("[FAIL] Pi models.json содержит невалидный JSON");
                all_ok = false;
            }
        }
    } else {
        println!("[INFO] Pi models.json отсутствует: {}", pi_path.display());
    }

    for (label, port) in [("proxy", cfg.proxy_port), ("fermion", cfg.fermion_port)] {
        if check_port_free(port) {
            println!("[OK] Порт {label} 127.0.0.1:{port} свободен");
        } else {
            println!(
                "[INFO] Порт {label} 127.0.0.1:{port} занят (вероятно, активный llmctl/fermion)"
            );
        }
    }

    if let Some(mp) = telemetry::system_memory_pressure() {
        println!(
            "[INFO] macOS memory_pressure: {}% free (RAM {:.1} GB)",
            mp.free_pct,
            mp.total_bytes as f64 / 1_073_741_824.0
        );
    }
    let suspects: Vec<_> = telemetry::find_heavy_and_suspect_processes(12)
        .into_iter()
        .filter(|p| p.suspect)
        .collect();
    if suspects.is_empty() {
        println!("[OK] Призрачных процессов opencode/antigravity не обнаружено");
    } else {
        println!("[WARN] Найдены процессы opencode/antigravity:");
        for p in suspects {
            println!(
                "  - pid={} ({}) {:.1} MB — {}",
                p.pid,
                p.name,
                p.footprint_bytes as f64 / 1_048_576.0,
                p.command
            );
        }
    }

    if !all_ok {
        eprintln!("Обнаружены проблемы окружения (см. выше).");
    }
    Ok(())
}
