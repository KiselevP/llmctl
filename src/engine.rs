use crate::config::{
    ctx_to_tokens, normalize_ctx, normalize_optional_choice, sync_pi_models_json, Config, KvMode,
    VALID_EFFORTS,
};
use crate::log_parser::{parse_fermion_line, ParsedLogEvent};
use crate::metrics::{MetricsSnapshot, SessionMetrics};
use crate::models::{self, ModelCatalog};
use crate::telemetry::{self, DiskCacheInfo, MemoryPressureInfo, RamGuardReport};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, Mutex, RwLock};

const MAX_LOG_LINES: usize = 100;
const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(90);
const HEALTH_POLL_INTERVAL: Duration = Duration::from_millis(250);
const GRACEFUL_SHUTDOWN_WAIT: Duration = Duration::from_secs(4);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum EngineState {
    Unloaded,
    Loading {
        model: String,
        display_name: String,
    },
    Running {
        model: String,
        display_name: String,
        pid: u32,
        port: u16,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum DownloadState {
    Idle,
    Downloading {
        model: String,
        display_name: String,
        started_at: DateTime<Utc>,
        last_line: String,
    },
    Failed {
        model: String,
        error: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatusSnapshot {
    pub engine: EngineState,
    pub download: DownloadState,
    pub config: Config,
    pub catalog: ModelCatalog,
    pub metrics: MetricsSnapshot,
    pub daemon_footprint_bytes: u64,
    pub engine_footprint_bytes: Option<u64>,
    pub memory_pressure: Option<MemoryPressureInfo>,
    pub disk_cache: DiskCacheInfo,
    pub ram_guard: Option<RamGuardReport>,
    pub idle_seconds: Option<u64>,
    pub timestamp: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub enum TrayEvent {
    StatusUpdated(Box<StatusSnapshot>),
    QuitRequested,
}

pub type TrayNotifier = Box<dyn Fn(TrayEvent) + Send + Sync>;

struct ChildHandle {
    child: Child,
    pid: u32,
    model: String,
    display_name: String,
    port: u16,
}

pub struct DaemonCore {
    pub config: RwLock<Config>,
    pub state: RwLock<EngineState>,
    pub download_state: RwLock<DownloadState>,
    pub catalog: RwLock<ModelCatalog>,
    pub metrics: RwLock<SessionMetrics>,
    pub ram_guard: RwLock<Option<RamGuardReport>>,
    pub memory_pressure: RwLock<Option<MemoryPressureInfo>>,
    pub disk_cache: RwLock<DiskCacheInfo>,
    pub engine_footprint_bytes: RwLock<Option<u64>>,
    pub log_buffer: RwLock<VecDeque<String>>,
    pub log_tx: broadcast::Sender<String>,
    pub status_tx: broadcast::Sender<StatusSnapshot>,
    pub http_client: reqwest::Client,
    pub tray_notifier: RwLock<Option<TrayNotifier>>,
    op_lock: Mutex<()>,
    download_lock: Mutex<()>,
    download_child_pid: Mutex<Option<u32>>,
    download_cancelled: AtomicBool,
    child: Mutex<Option<ChildHandle>>,
    started_at: RwLock<Option<Instant>>,
    last_activity: RwLock<Option<Instant>>,
    daemon_log_path: PathBuf,
    engine_log_path: PathBuf,
    last_cache_scan: Mutex<Option<Instant>>,
    last_tray_key: Mutex<String>,
}

impl DaemonCore {
    pub fn new(config: Config) -> Result<Arc<Self>> {
        let state_dir = Config::state_dir()?;
        fs::create_dir_all(&state_dir)
            .with_context(|| format!("failed to create state dir {}", state_dir.display()))?;
        let daemon_log_path = state_dir.join("daemon.log");
        let engine_log_path = state_dir.join("engine.log");

        let http_client = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .build()
            .context("failed to build reqwest client")?;

        let (log_tx, _) = broadcast::channel(256);
        let (status_tx, _) = broadcast::channel(64);

        let initial_pressure = telemetry::system_memory_pressure();
        let initial_cache = telemetry::disk_cache_info();
        let initial_catalog = config
            .resolved_fermion_bin()
            .ok()
            .and_then(|bin| models::fetch_catalog(&bin).ok())
            .unwrap_or_default();

        Ok(Arc::new(Self {
            config: RwLock::new(config),
            state: RwLock::new(EngineState::Unloaded),
            download_state: RwLock::new(DownloadState::Idle),
            catalog: RwLock::new(initial_catalog),
            metrics: RwLock::new(SessionMetrics::default()),
            ram_guard: RwLock::new(None),
            memory_pressure: RwLock::new(initial_pressure),
            disk_cache: RwLock::new(initial_cache),
            engine_footprint_bytes: RwLock::new(None),
            log_buffer: RwLock::new(VecDeque::with_capacity(MAX_LOG_LINES)),
            log_tx,
            status_tx,
            http_client,
            tray_notifier: RwLock::new(None),
            op_lock: Mutex::new(()),
            download_lock: Mutex::new(()),
            download_child_pid: Mutex::new(None),
            download_cancelled: AtomicBool::new(false),
            child: Mutex::new(None),
            started_at: RwLock::new(None),
            last_activity: RwLock::new(None),
            daemon_log_path,
            engine_log_path,
            last_cache_scan: Mutex::new(Some(Instant::now())),
            last_tray_key: Mutex::new(String::new()),
        }))
    }

    pub async fn set_tray_notifier<F>(&self, f: F)
    where
        F: Fn(TrayEvent) + Send + Sync + 'static,
    {
        *self.tray_notifier.write().await = Some(Box::new(f));
    }

    pub async fn request_tray_quit(&self) {
        if let Some(cb) = self.tray_notifier.read().await.as_ref() {
            cb(TrayEvent::QuitRequested);
        }
    }

    pub fn log_daemon(&self, msg: &str) {
        let line = format!("[{}] {msg}", Utc::now().format("%Y-%m-%d %H:%M:%S"));
        append_rotating_log(&self.daemon_log_path, &line);
        tracing::info!("{msg}");
    }

    async fn push_engine_log(self: &Arc<Self>, line: String) {
        append_rotating_log(&self.engine_log_path, &line);
        {
            let mut buf = self.log_buffer.write().await;
            if buf.len() >= MAX_LOG_LINES {
                buf.pop_front();
            }
            buf.push_back(line.clone());
        }
        let _ = self.log_tx.send(line.clone());

        if let Some(ev) = parse_fermion_line(&line) {
            let mut metrics = self.metrics.write().await;
            match ev {
                ParsedLogEvent::Load(load) => {
                    metrics.record_load(load);
                }
                ParsedLogEvent::Inference(inf) => {
                    metrics.record_inference_log(&inf);
                }
            }
        }
    }

    pub async fn buffered_logs(&self) -> Vec<String> {
        self.log_buffer.read().await.iter().cloned().collect()
    }

    pub async fn snapshot(&self) -> StatusSnapshot {
        let engine = self.state.read().await.clone();
        let download = self.download_state.read().await.clone();
        let config = self.config.read().await.clone();
        let catalog = self.catalog.read().await.clone();
        let metrics = self.metrics.read().await.snapshot();
        let daemon_footprint_bytes =
            telemetry::process_phys_footprint_bytes(std::process::id()).unwrap_or(0);
        let engine_footprint_bytes = *self.engine_footprint_bytes.read().await;
        let memory_pressure = self.memory_pressure.read().await.clone();
        let disk_cache = self.disk_cache.read().await.clone();
        let ram_guard = self.ram_guard.read().await.clone();

        let idle_seconds = match engine {
            EngineState::Running { .. } => {
                if metrics.active_requests > 0 {
                    Some(0)
                } else {
                    self.last_activity
                        .read()
                        .await
                        .or(*self.started_at.read().await)
                        .map(|t| t.elapsed().as_secs())
                }
            }
            _ => None,
        };

        StatusSnapshot {
            engine,
            download,
            config,
            catalog,
            metrics,
            daemon_footprint_bytes,
            engine_footprint_bytes,
            memory_pressure,
            disk_cache,
            ram_guard,
            idle_seconds,
            timestamp: Utc::now(),
        }
    }

    pub async fn broadcast_status(&self) {
        let snap = self.snapshot().await;
        let _ = self.status_tx.send(snap.clone());

        let tray_key = compute_tray_key(&snap);
        let should_notify_tray = {
            let mut last = self.last_tray_key.lock().await;
            if *last != tray_key {
                *last = tray_key;
                true
            } else {
                false
            }
        };
        if should_notify_tray {
            if let Some(cb) = self.tray_notifier.read().await.as_ref() {
                cb(TrayEvent::StatusUpdated(Box::new(snap)));
            }
        }
    }

    pub async fn touch_activity(&self) {
        *self.last_activity.write().await = Some(Instant::now());
    }

    pub async fn refresh_catalog(&self) -> Result<ModelCatalog> {
        let bin = self.config.read().await.resolved_fermion_bin()?;
        let cat = tokio::task::spawn_blocking(move || models::fetch_catalog(&bin))
            .await
            .context("catalog refresh task failed")??;
        *self.catalog.write().await = cat.clone();
        self.broadcast_status().await;
        Ok(cat)
    }

    pub async fn active_port(&self) -> Option<u16> {
        match *self.state.read().await {
            EngineState::Running { port, .. } => Some(port),
            _ => None,
        }
    }

    pub async fn ensure_running(self: &Arc<Self>, model: &str) -> Result<(String, u16)> {
        if let EngineState::Running {
            model: ref cur,
            port,
            ..
        } = *self.state.read().await
        {
            let target_alias = self.catalog.read().await.canonical_alias(model);
            let cur_alias = self.catalog.read().await.canonical_alias(cur);
            if cur_alias.eq_ignore_ascii_case(&target_alias) {
                return Ok((cur.clone(), port));
            }
        }
        self.start_model(Some(model.to_string()), None, None, None, true)
            .await
    }

    pub async fn cancel_download(&self) -> bool {
        let pid_opt = *self.download_child_pid.lock().await;
        let Some(pid) = pid_opt else {
            return false;
        };
        self.download_cancelled.store(true, Ordering::SeqCst);
        self.log_daemon(&format!("Cancelling model download (pid={pid})"));
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
        }
        let kill_pid = pid;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            unsafe {
                libc::kill(-(kill_pid as libc::pid_t), libc::SIGKILL);
            }
        });
        true
    }

    pub async fn pull_model(self: &Arc<Self>, spec: String) -> Result<()> {
        let _dl_guard = self.download_lock.lock().await;
        self.download_cancelled.store(false, Ordering::SeqCst);

        let fermion_bin = self.config.read().await.resolved_fermion_bin()?;
        if !fermion_bin.exists() {
            return Err(anyhow!(
                "fermion binary not found at {}",
                fermion_bin.display()
            ));
        }

        let (canonical, display_name, already_installed) = {
            let cat = self.catalog.read().await;
            (
                cat.canonical_alias(&spec),
                cat.display_name(&spec),
                cat.is_installed(&spec),
            )
        };

        if already_installed {
            self.log_daemon(&format!("Model {display_name} is already installed"));
            let _ = self.refresh_catalog().await;
            return Ok(());
        }

        let python = models::venv_python_for(&fermion_bin);
        self.log_daemon(&format!(
            "Downloading {display_name} ({canonical}) via {}",
            python.display()
        ));

        *self.download_state.write().await = DownloadState::Downloading {
            model: canonical.clone(),
            display_name: display_name.clone(),
            started_at: Utc::now(),
            last_line: format!("Подготовка к загрузке {display_name}…"),
        };
        self.broadcast_status().await;

        let mut cmd = Command::new(&python);
        for var in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env_remove(var);
        }
        cmd.args(["-u", "-c", models::DOWNLOAD_PY_SCRIPT, &canonical])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let err = format!("failed to start downloader: {e}");
                *self.download_state.write().await = DownloadState::Failed {
                    model: canonical,
                    error: err.clone(),
                };
                self.broadcast_status().await;
                return Err(anyhow!(err));
            }
        };

        let pid = child.id().unwrap_or(0);
        *self.download_child_pid.lock().await = Some(pid);

        let last_broadcast = Arc::new(Mutex::new(Instant::now()));

        if let Some(stdout) = child.stdout.take() {
            let core = Arc::clone(self);
            let lb = Arc::clone(&last_broadcast);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let clean = sanitize_progress_line(&line);
                    if !clean.is_empty() {
                        core.update_download_line(clean.clone(), &lb).await;
                        core.push_engine_log(clean).await;
                    }
                }
            });
        }

        if let Some(stderr) = child.stderr.take() {
            let core = Arc::clone(self);
            let lb = Arc::clone(&last_broadcast);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let clean = sanitize_progress_line(&line);
                    if !clean.is_empty() {
                        core.update_download_line(clean.clone(), &lb).await;
                        core.push_engine_log(clean).await;
                    }
                }
            });
        }

        let status = child.wait().await;
        *self.download_child_pid.lock().await = None;

        let cancelled = self.download_cancelled.load(Ordering::SeqCst);
        match status {
            Ok(s) if s.success() && !cancelled => {
                self.log_daemon(&format!("Successfully downloaded {display_name}"));
                *self.download_state.write().await = DownloadState::Idle;
                let _ = self.refresh_catalog().await;
                self.refresh_disk_cache().await;
                self.broadcast_status().await;
                Ok(())
            }
            Ok(s) => {
                let msg = if cancelled {
                    format!("Загрузка {display_name} отменена")
                } else {
                    format!("Загрузка {display_name} завершилась с ошибкой ({s})")
                };
                self.log_daemon(&msg);
                *self.download_state.write().await = DownloadState::Failed {
                    model: canonical,
                    error: msg.clone(),
                };
                self.broadcast_status().await;
                Err(anyhow!(msg))
            }
            Err(e) => {
                let msg = format!("Ошибка ожидания загрузчика {display_name}: {e}");
                self.log_daemon(&msg);
                *self.download_state.write().await = DownloadState::Failed {
                    model: canonical,
                    error: msg.clone(),
                };
                self.broadcast_status().await;
                Err(anyhow!(msg))
            }
        }
    }

    async fn update_download_line(&self, line: String, last_broadcast: &Mutex<Instant>) {
        if let DownloadState::Downloading { last_line, .. } =
            &mut *self.download_state.write().await
        {
            *last_line = line;
        }
        let should_broadcast = {
            let mut last = last_broadcast.lock().await;
            if last.elapsed() >= Duration::from_millis(450) {
                *last = Instant::now();
                true
            } else {
                false
            }
        };
        if should_broadcast {
            self.broadcast_status().await;
        }
    }

    pub async fn start_model(
        self: &Arc<Self>,
        model_override: Option<String>,
        ctx_override: Option<String>,
        kv_override: Option<KvMode>,
        effort_override: Option<String>,
        auto_pull: bool,
    ) -> Result<(String, u16)> {
        let _guard = self.op_lock.lock().await;

        let cfg = {
            let mut c = self.config.write().await;
            let mut changed = false;
            if let Some(ctx) = ctx_override {
                c.ctx = normalize_ctx(&ctx)?;
                changed = true;
            }
            if let Some(kv) = kv_override {
                c.kv_mode = kv;
                changed = true;
            }
            if let Some(eff) = effort_override {
                c.effort = normalize_optional_choice(Some(eff), VALID_EFFORTS, "effort")?;
                changed = true;
            }
            if changed {
                c.save()?;
                if let Ok(tokens) = ctx_to_tokens(&c.ctx) {
                    if let Ok(pi_path) = Config::pi_models_path() {
                        let _ = sync_pi_models_json(&pi_path, tokens, c.proxy_port);
                    }
                }
            }
            c.clone()
        };

        let raw_model = model_override.unwrap_or_else(|| cfg.default_model.clone());
        let (canonical, display_name, installed) = {
            let cat = self.catalog.read().await;
            (
                cat.canonical_alias(&raw_model),
                cat.display_name(&raw_model),
                cat.is_installed(&raw_model),
            )
        };
        let target_port = cfg.fermion_port;

        if let Some(existing) = self.child.lock().await.as_ref() {
            if existing.model.eq_ignore_ascii_case(&canonical) && existing.port == target_port {
                return Ok((existing.model.clone(), target_port));
            }
        }

        if !installed {
            if auto_pull {
                self.pull_model(canonical.clone()).await?;
            } else {
                return Err(anyhow!(
                    "Модель {display_name} не скачана. Сначала выполните загрузку (llmctl pull {canonical})."
                ));
            }
        }

        self.stop_engine_locked().await;

        // Pre-flight RAM Guard check.
        let guard_report = telemetry::preflight_ram_guard(cfg.ram_guard_min_free_pct);
        if guard_report.low_memory {
            let names: Vec<String> = guard_report
                .heavy_processes
                .iter()
                .take(3)
                .map(|p| {
                    let tag = if p.suspect { " [!]" } else { "" };
                    format!(
                        "{}{} ({:.1} GB)",
                        p.name,
                        tag,
                        p.footprint_bytes as f64 / 1_073_741_824.0
                    )
                })
                .collect();
            let summary = if names.is_empty() {
                format!(
                    "Свободно {}% памяти (порог {}%)",
                    guard_report.free_pct, guard_report.min_free_pct
                )
            } else {
                format!(
                    "Свободно {}% RAM. Тяжёлые: {}",
                    guard_report.free_pct,
                    names.join(", ")
                )
            };
            self.log_daemon(&format!("RAM Guard warning: {summary}"));
            telemetry::send_macos_notification("LLMControl — мало памяти", &summary);
        }
        *self.ram_guard.write().await = Some(guard_report);

        *self.state.write().await = EngineState::Loading {
            model: canonical.clone(),
            display_name: display_name.clone(),
        };
        self.metrics.write().await.clear_load();
        *self.engine_footprint_bytes.write().await = None;
        self.broadcast_status().await;

        let bin = cfg.resolved_fermion_bin()?;
        if !bin.exists() {
            let msg = format!(
                "fermion binary not found at {} (run install.sh or llmctl doctor)",
                bin.display()
            );
            *self.state.write().await = EngineState::Error {
                message: msg.clone(),
            };
            self.log_daemon(&msg);
            self.broadcast_status().await;
            return Err(anyhow!(msg));
        }

        let args = models::build_serve_args(&canonical, &cfg);
        let mut cmd = Command::new(&bin);
        for var in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
        ] {
            cmd.env_remove(var);
        }
        cmd.args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true);

        let spawn_start = Instant::now();
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("failed to spawn {display_name}: {e}");
                *self.state.write().await = EngineState::Error {
                    message: msg.clone(),
                };
                self.log_daemon(&msg);
                self.broadcast_status().await;
                return Err(anyhow!(msg));
            }
        };

        let pid = child.id().unwrap_or(0);
        self.log_daemon(&format!(
            "Spawned {display_name} (pid={pid}, port={target_port}, args={})",
            args.join(" ")
        ));

        if let Some(stdout) = child.stdout.take() {
            let core = Arc::clone(self);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    core.push_engine_log(line).await;
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let core = Arc::clone(self);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    core.push_engine_log(line).await;
                }
            });
        }

        *self.child.lock().await = Some(ChildHandle {
            child,
            pid,
            model: canonical.clone(),
            display_name: display_name.clone(),
            port: target_port,
        });

        let ready = self.wait_for_readiness(target_port).await;
        if let Err(err) = ready {
            self.stop_engine_locked().await;
            let msg = format!("{display_name} failed to start: {err}");
            *self.state.write().await = EngineState::Error {
                message: msg.clone(),
            };
            self.log_daemon(&msg);
            self.broadcast_status().await;
            return Err(anyhow!(msg));
        }

        let startup_secs = spawn_start.elapsed().as_secs_f64();
        self.metrics.write().await.record_startup_time(startup_secs);
        *self.started_at.write().await = Some(Instant::now());
        *self.last_activity.write().await = Some(Instant::now());
        *self.engine_footprint_bytes.write().await = telemetry::process_phys_footprint_bytes(pid);
        *self.state.write().await = EngineState::Running {
            model: canonical.clone(),
            display_name: display_name.clone(),
            pid,
            port: target_port,
        };
        self.log_daemon(&format!(
            "{display_name} is ready on 127.0.0.1:{target_port} (pid={pid}, startup={startup_secs:.2}s)"
        ));
        self.broadcast_status().await;
        Ok((canonical, target_port))
    }

    async fn wait_for_readiness(&self, port: u16) -> Result<()> {
        let models_url = format!("http://127.0.0.1:{port}/v1/models");
        let health_url = format!("http://127.0.0.1:{port}/health");
        let deadline = Instant::now() + STARTUP_TIMEOUT;

        loop {
            if Instant::now() >= deadline {
                return Err(anyhow!(
                    "timed out after {}s waiting for {models_url} / {health_url}",
                    STARTUP_TIMEOUT.as_secs()
                ));
            }

            if let Some(handle) = self.child.lock().await.as_mut() {
                if let Some(status) = handle.child.try_wait()? {
                    return Err(anyhow!("process exited early with {status}"));
                }
            }

            for url in [&models_url, &health_url] {
                if let Ok(resp) = self
                    .http_client
                    .get(url)
                    .timeout(Duration::from_secs(2))
                    .send()
                    .await
                {
                    if resp.status().is_success() {
                        return Ok(());
                    }
                }
            }

            tokio::time::sleep(HEALTH_POLL_INTERVAL).await;
        }
    }

    pub async fn stop_engine(&self) {
        let _guard = self.op_lock.lock().await;
        self.stop_engine_locked().await;
        *self.state.write().await = EngineState::Unloaded;
        self.metrics.write().await.clear_load();
        *self.engine_footprint_bytes.write().await = None;
        *self.started_at.write().await = None;
        *self.last_activity.write().await = None;
        self.broadcast_status().await;
    }

    pub async fn restart_engine(self: &Arc<Self>) -> Result<(String, u16)> {
        let target = match *self.state.read().await {
            EngineState::Running { ref model, .. } | EngineState::Loading { ref model, .. } => {
                model.clone()
            }
            _ => self.config.read().await.default_model.clone(),
        };
        self.stop_engine().await;
        self.start_model(Some(target), None, None, None, false)
            .await
    }

    pub async fn switch_model(
        self: &Arc<Self>,
        target: String,
        auto_pull: bool,
    ) -> Result<(String, u16)> {
        self.start_model(Some(target), None, None, None, auto_pull)
            .await
    }

    async fn stop_engine_locked(&self) {
        let Some(mut handle) = self.child.lock().await.take() else {
            return;
        };
        let pgid = handle.pid as libc::pid_t;
        self.log_daemon(&format!(
            "Stopping {} (pid={}, pgid={pgid})",
            handle.display_name, handle.pid
        ));

        if pgid > 0 {
            unsafe {
                libc::kill(-pgid, libc::SIGTERM);
            }
        } else {
            let _ = handle.child.start_kill();
        }

        let wait_res = tokio::time::timeout(GRACEFUL_SHUTDOWN_WAIT, handle.child.wait()).await;
        if wait_res.is_err() {
            self.log_daemon(&format!(
                "{} did not exit after SIGTERM, sending SIGKILL",
                handle.display_name
            ));
            if pgid > 0 {
                unsafe {
                    libc::kill(-pgid, libc::SIGKILL);
                }
            }
            let _ = handle.child.kill().await;
            let _ = handle.child.wait().await;
        }
    }

    pub fn spawn_monitor_task(self: &Arc<Self>) {
        let core = Arc::clone(self);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            loop {
                interval.tick().await;
                core.monitor_tick().await;
            }
        });
    }

    async fn monitor_tick(self: &Arc<Self>) {
        let pressure = telemetry::system_memory_pressure();
        *self.memory_pressure.write().await = pressure;

        let refresh_cache = {
            let mut last = self.last_cache_scan.lock().await;
            match *last {
                Some(t) if t.elapsed() < Duration::from_secs(30) => false,
                _ => {
                    *last = Some(Instant::now());
                    true
                }
            }
        };
        if refresh_cache {
            if let Ok(c) = tokio::task::spawn_blocking(telemetry::disk_cache_info).await {
                *self.disk_cache.write().await = c;
            }
        }

        let mut crashed_msg: Option<String> = None;
        let mut active_pid: Option<u32> = None;
        if let Ok(mut child_guard) = self.child.try_lock() {
            if let Some(handle) = child_guard.as_mut() {
                match handle.child.try_wait() {
                    Ok(Some(status)) => {
                        crashed_msg = Some(format!(
                            "{} exited unexpectedly with {status}",
                            handle.display_name
                        ));
                        *child_guard = None;
                    }
                    Ok(None) => {
                        active_pid = Some(handle.pid);
                    }
                    Err(e) => {
                        crashed_msg = Some(format!("failed to poll child status: {e}"));
                        *child_guard = None;
                    }
                }
            }
        }

        if let Some(msg) = crashed_msg {
            self.log_daemon(&msg);
            *self.state.write().await = EngineState::Error { message: msg };
            *self.engine_footprint_bytes.write().await = None;
            self.metrics.write().await.clear_load();
        } else if let Some(pid) = active_pid {
            *self.engine_footprint_bytes.write().await =
                telemetry::process_phys_footprint_bytes(pid);
        }

        let idle_timeout_mins = self.config.read().await.idle_timeout_mins;
        let should_unload = if idle_timeout_mins > 0 {
            let is_running = matches!(*self.state.read().await, EngineState::Running { .. });
            let active_reqs = self.metrics.read().await.active_requests;
            if is_running && active_reqs == 0 {
                self.last_activity
                    .read()
                    .await
                    .or(*self.started_at.read().await)
                    .map(|t| t.elapsed() >= Duration::from_secs(idle_timeout_mins * 60))
                    .unwrap_or(false)
            } else {
                false
            }
        } else {
            false
        };

        if should_unload {
            self.log_daemon(&format!(
                "Idle timeout ({idle_timeout_mins}m) reached — unloading model to free RAM"
            ));
            self.stop_engine().await;
            return;
        }

        self.broadcast_status().await;
    }

    pub async fn refresh_disk_cache(&self) {
        if let Ok(info) = tokio::task::spawn_blocking(telemetry::disk_cache_info).await {
            *self.disk_cache.write().await = info;
        }
    }
}

fn compute_tray_key(snap: &StatusSnapshot) -> String {
    let eng_key = match &snap.engine {
        EngineState::Unloaded => "u".to_string(),
        EngineState::Loading { model, .. } => format!("l:{model}"),
        EngineState::Running { model, .. } => {
            let gb_tenth = snap
                .engine_footprint_bytes
                .map(|b| (b as f64 / 107_374_182.4).round() as i64)
                .unwrap_or(-1);
            format!("r:{model}:{gb_tenth}")
        }
        EngineState::Error { message } => format!("e:{message}"),
    };
    let dl_key = match &snap.download {
        DownloadState::Idle => "i".to_string(),
        DownloadState::Downloading { model, .. } => format!("d:{model}"),
        DownloadState::Failed { model, .. } => format!("f:{model}"),
    };
    let free = snap
        .memory_pressure
        .as_ref()
        .map(|m| m.free_pct)
        .unwrap_or(0);
    let installed = snap.catalog.all_models().filter(|m| m.installed).count();
    format!(
        "{eng_key}|{dl_key}|{free}|{}|{}|{}|{installed}",
        snap.config.default_model, snap.config.ctx, snap.config.idle_timeout_mins
    )
}

fn sanitize_progress_line(raw: &str) -> String {
    raw.split('\r')
        .next_back()
        .unwrap_or(raw)
        .trim()
        .chars()
        .take(220)
        .collect()
}

fn append_rotating_log(path: &Path, line: &str) {
    if let Ok(meta) = fs::metadata(path) {
        if meta.len() >= MAX_LOG_FILE_BYTES {
            let backup = path.with_file_name(format!(
                "{}.1",
                path.file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("llmctl.log")
            ));
            let _ = fs::rename(path, backup);
        }
    }
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "{line}");
    }
}
