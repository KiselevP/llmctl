use crate::engine::{DaemonCore, DownloadState, EngineState, StatusSnapshot, TrayEvent};
use crate::models::CatalogModel;
use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use tao::event::Event;
use tao::event_loop::{ControlFlow, EventLoopBuilder};
#[cfg(target_os = "macos")]
use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIconBuilder};

#[derive(Clone, Copy, PartialEq, Eq)]
enum IconKind {
    Running,
    Unloaded,
    BusyOrError,
}

fn make_template_icon(kind: IconKind) -> Icon {
    let size: usize = 22;
    let mut rgba = vec![0u8; size * size * 4];
    let center = (size as f32 - 1.0) / 2.0;

    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let angle = dy.atan2(dx);

            let alpha = match kind {
                IconKind::Running => {
                    if (6.5..=8.6).contains(&dist) || dist <= 3.8 {
                        255u8
                    } else if (6.0..=9.1).contains(&dist) || dist <= 4.3 {
                        120u8
                    } else {
                        0u8
                    }
                }
                IconKind::Unloaded => {
                    if (6.8..=8.3).contains(&dist) {
                        190u8
                    } else if (6.3..=8.8).contains(&dist) {
                        80u8
                    } else {
                        0u8
                    }
                }
                IconKind::BusyOrError => {
                    let sector = ((angle + std::f32::consts::PI) / (std::f32::consts::PI / 3.0))
                        .floor() as i32;
                    if ((6.6..=8.6).contains(&dist) && sector % 2 == 0) || dist <= 2.4 {
                        255u8
                    } else {
                        0u8
                    }
                }
            };

            let idx = (y * size + x) * 4;
            rgba[idx] = 255;
            rgba[idx + 1] = 255;
            rgba[idx + 2] = 255;
            rgba[idx + 3] = alpha;
        }
    }

    Icon::from_rgba(rgba, size as u32, size as u32).expect("valid tray RGBA icon")
}

fn format_model_label(m: &CatalogModel, active_model: Option<&str>) -> String {
    let is_active = active_model.map(|a| m.matches(a)).unwrap_or(false);
    let prefix = if is_active {
        "●"
    } else if m.installed {
        "✓"
    } else {
        "↓"
    };
    let size = m
        .download_bytes
        .map(|b| format!(" ({:.0} MB)", b as f64 / 1_000_000.0))
        .unwrap_or_default();
    format!("{prefix} {}{size}", m.name)
}

fn format_status_line(snap: &StatusSnapshot) -> String {
    let free = snap
        .memory_pressure
        .as_ref()
        .map(|m| format!(" · RAM {}% free", m.free_pct))
        .unwrap_or_default();

    if let DownloadState::Downloading { display_name, .. } = &snap.download {
        return format!("Загрузка {display_name}…");
    }

    match &snap.engine {
        EngineState::Running { display_name, .. } => {
            let mem_gb = snap
                .engine_footprint_bytes
                .filter(|&b| b > 0)
                .map(|b| b as f64 / 1_073_741_824.0)
                .or_else(|| snap.metrics.load_info.as_ref().map(|l| l.res_gb));
            let mem_str = mem_gb.map(|g| format!(" · {g:.1} GB")).unwrap_or_default();
            let ctx_str = format!(" · {} ctx", snap.config.ctx.to_uppercase());
            format!("{display_name}{mem_str}{ctx_str}")
        }
        EngineState::Loading { display_name, .. } => format!("Загрузка {display_name}…"),
        EngineState::Error { .. } => format!("Ошибка движка{free}"),
        EngineState::Unloaded => format!("Остановлена{free}"),
    }
}

pub fn run_tray_loop(
    core: Arc<DaemonCore>,
    rt_handle: tokio::runtime::Handle,
) -> anyhow::Result<()> {
    let mut event_loop = EventLoopBuilder::<TrayEvent>::with_user_event().build();
    #[cfg(target_os = "macos")]
    event_loop.set_activation_policy(ActivationPolicy::Accessory);

    let proxy = event_loop.create_proxy();
    rt_handle.block_on(async {
        core.set_tray_notifier(move |ev| {
            let _ = proxy.send_event(ev);
        })
        .await;
    });

    let icon_running = make_template_icon(IconKind::Running);
    let icon_unloaded = make_template_icon(IconKind::Unloaded);
    let icon_busy = make_template_icon(IconKind::BusyOrError);

    let initial_snap = rt_handle.block_on(core.snapshot());

    let status_item = MenuItem::new("Остановлена", false, None);
    let start_default = MenuItem::new("Запустить модель", true, None);
    let unload_item = MenuItem::new("Выгрузить модель", false, None);
    let open_dashboard = MenuItem::new("Открыть веб-панель", true, None);

    // Dynamic submenu of all Fermion catalog models
    let models_submenu = Submenu::new("Модели Fermion", true);
    let mut model_items: Vec<(String, MenuItem)> = Vec::new();
    let mut model_id_map: HashMap<MenuId, String> = HashMap::new();

    for m in &initial_snap.catalog.llm {
        let alias = m.primary_alias().to_string();
        let item = MenuItem::new(format_model_label(m, None), true, None);
        models_submenu.append(&item)?;
        model_id_map.insert(item.id().clone(), alias.clone());
        model_items.push((alias, item));
    }
    if !initial_snap.catalog.llm.is_empty() && !initial_snap.catalog.speech.is_empty() {
        models_submenu.append(&PredefinedMenuItem::separator())?;
    }
    for m in &initial_snap.catalog.speech {
        let alias = m.primary_alias().to_string();
        let item = MenuItem::new(format_model_label(m, None), true, None);
        models_submenu.append(&item)?;
        model_id_map.insert(item.id().clone(), alias.clone());
        model_items.push((alias, item));
    }

    let idle_10 = CheckMenuItem::new("10 мин", true, false, None);
    let idle_15 = CheckMenuItem::new("15 мин", true, true, None);
    let idle_30 = CheckMenuItem::new("30 мин", true, false, None);
    let idle_off = CheckMenuItem::new("Выкл", true, false, None);
    let idle_submenu = Submenu::with_items(
        "Автовыгрузка: 15 мин",
        true,
        &[&idle_10, &idle_15, &idle_30, &idle_off],
    )?;

    let quit_item = MenuItem::new("Выход", true, None);

    let menu = Menu::with_items(&[
        &status_item,
        &PredefinedMenuItem::separator(),
        &start_default,
        &models_submenu,
        &unload_item,
        &PredefinedMenuItem::separator(),
        &open_dashboard,
        &idle_submenu,
        &PredefinedMenuItem::separator(),
        &quit_item,
    ])?;

    let tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("LLMControl (Fermion)")
        .with_icon(icon_unloaded.clone())
        .with_icon_as_template(true)
        .build()?;

    let mut current_icon_kind = IconKind::Unloaded;
    let mut cache = TrayTextCache::default();
    apply_snapshot(
        &initial_snap,
        &status_item,
        &start_default,
        &unload_item,
        &model_items,
        &idle_submenu,
        &idle_10,
        &idle_15,
        &idle_30,
        &idle_off,
        &tray_icon,
        &icon_running,
        &icon_unloaded,
        &icon_busy,
        &mut current_icon_kind,
        &mut cache,
    );

    let menu_rx = MenuEvent::receiver();
    let id_start = start_default.id().clone();
    let id_unload = unload_item.id().clone();
    let id_dashboard = open_dashboard.id().clone();
    let id_idle_10 = idle_10.id().clone();
    let id_idle_15 = idle_15.id().clone();
    let id_idle_30 = idle_30.id().clone();
    let id_idle_off = idle_off.id().clone();
    let id_quit = quit_item.id().clone();

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;

        while let Ok(menu_ev) = menu_rx.try_recv() {
            let id = menu_ev.id;
            if let Some(model_alias) = model_id_map.get(&id).cloned() {
                let c = Arc::clone(&core);
                rt_handle.spawn(async move {
                    let installed = c.catalog.read().await.is_installed(&model_alias);
                    if installed {
                        let _ = c.switch_model(model_alias, false).await;
                    } else {
                        let _ = c.pull_model(model_alias).await;
                    }
                });
            } else if id == id_start {
                let c = Arc::clone(&core);
                rt_handle.spawn(async move {
                    let _ = c.start_model(None, None, None, None, true).await;
                });
            } else if id == id_unload {
                let c = Arc::clone(&core);
                rt_handle.spawn(async move {
                    c.stop_engine().await;
                });
            } else if id == id_dashboard {
                let url = rt_handle.block_on(async { core.config.read().await.admin_url() });
                let _ = Command::new("open").arg(url).spawn();
            } else if id == id_idle_10 || id == id_idle_15 || id == id_idle_30 || id == id_idle_off
            {
                let mins = if id == id_idle_10 {
                    10
                } else if id == id_idle_15 {
                    15
                } else if id == id_idle_30 {
                    30
                } else {
                    0
                };
                let c = Arc::clone(&core);
                rt_handle.spawn(async move {
                    {
                        let mut cfg = c.config.write().await;
                        cfg.idle_timeout_mins = mins;
                        let _ = cfg.save();
                    }
                    c.broadcast_status().await;
                });
            } else if id == id_quit {
                core.log_daemon("Quit selected from menu bar");
                rt_handle.block_on(async {
                    core.cancel_download().await;
                    core.stop_engine().await;
                });
                *control_flow = ControlFlow::Exit;
                return;
            }
        }

        if let Event::UserEvent(ev) = event {
            match ev {
                TrayEvent::StatusUpdated(snap) => {
                    apply_snapshot(
                        &snap,
                        &status_item,
                        &start_default,
                        &unload_item,
                        &model_items,
                        &idle_submenu,
                        &idle_10,
                        &idle_15,
                        &idle_30,
                        &idle_off,
                        &tray_icon,
                        &icon_running,
                        &icon_unloaded,
                        &icon_busy,
                        &mut current_icon_kind,
                        &mut cache,
                    );
                }
                TrayEvent::QuitRequested => {
                    rt_handle.block_on(async {
                        core.cancel_download().await;
                        core.stop_engine().await;
                    });
                    *control_flow = ControlFlow::Exit;
                }
            }
        }
    });
}

#[derive(Default)]
struct TrayTextCache {
    status: String,
    start_text: String,
    start_enabled: Option<bool>,
    unload_enabled: Option<bool>,
    idle_title: String,
    idle_mins: Option<u64>,
    model_labels: HashMap<String, String>,
}

#[allow(clippy::too_many_arguments)]
fn apply_snapshot(
    snap: &StatusSnapshot,
    status_item: &MenuItem,
    start_default: &MenuItem,
    unload_item: &MenuItem,
    model_items: &[(String, MenuItem)],
    idle_submenu: &Submenu,
    idle_10: &CheckMenuItem,
    idle_15: &CheckMenuItem,
    idle_30: &CheckMenuItem,
    idle_off: &CheckMenuItem,
    tray_icon: &tray_icon::TrayIcon,
    icon_running: &Icon,
    icon_unloaded: &Icon,
    icon_busy: &Icon,
    current_icon_kind: &mut IconKind,
    cache: &mut TrayTextCache,
) {
    let status_text = format_status_line(snap);
    if cache.status != status_text {
        status_item.set_text(&status_text);
        cache.status = status_text;
    }

    let default_name = snap.catalog.display_name(&snap.config.default_model);
    let active_model = match &snap.engine {
        EngineState::Running { model, .. } => Some(model.as_str()),
        _ => None,
    };

    let downloading = matches!(snap.download, DownloadState::Downloading { .. });
    let (start_text, start_enabled, unload_enabled, target_kind) = if downloading {
        (
            format!("Запустить {default_name}"),
            false,
            active_model.is_some(),
            IconKind::BusyOrError,
        )
    } else {
        match &snap.engine {
            EngineState::Running { .. } => (
                format!("Запустить {default_name}"),
                false,
                true,
                IconKind::Running,
            ),
            EngineState::Loading { .. } => {
                (cache.start_text.clone(), false, true, IconKind::BusyOrError)
            }
            EngineState::Error { .. } => (
                format!("Запустить {default_name}"),
                true,
                false,
                IconKind::BusyOrError,
            ),
            EngineState::Unloaded => (
                format!("Запустить {default_name}"),
                true,
                false,
                IconKind::Unloaded,
            ),
        }
    };

    if !start_text.is_empty() && cache.start_text != start_text {
        start_default.set_text(&start_text);
        cache.start_text = start_text;
    }
    if cache.start_enabled != Some(start_enabled) {
        start_default.set_enabled(start_enabled);
        cache.start_enabled = Some(start_enabled);
    }
    if cache.unload_enabled != Some(unload_enabled) {
        unload_item.set_enabled(unload_enabled);
        cache.unload_enabled = Some(unload_enabled);
    }

    for (alias, item) in model_items {
        if let Some(m) = snap.catalog.find(alias) {
            let label = format_model_label(m, active_model);
            if cache.model_labels.get(alias).map(String::as_str) != Some(label.as_str()) {
                item.set_text(&label);
                cache.model_labels.insert(alias.clone(), label);
            }
        }
    }

    if *current_icon_kind != target_kind {
        let icon = match target_kind {
            IconKind::Running => icon_running,
            IconKind::Unloaded => icon_unloaded,
            IconKind::BusyOrError => icon_busy,
        };
        let _ = tray_icon.set_icon(Some(icon.clone()));
        tray_icon.set_icon_as_template(true);
        *current_icon_kind = target_kind;
    }

    let mins = snap.config.idle_timeout_mins;
    if cache.idle_mins != Some(mins) {
        let idle_title = if mins == 0 {
            "Автовыгрузка: Выкл".to_string()
        } else {
            format!("Автовыгрузка: {mins} мин")
        };
        if cache.idle_title != idle_title {
            idle_submenu.set_text(&idle_title);
            cache.idle_title = idle_title;
        }
        idle_10.set_checked(mins == 10);
        idle_15.set_checked(mins == 15);
        idle_30.set_checked(mins == 30);
        idle_off.set_checked(mins == 0);
        cache.idle_mins = Some(mins);
    }
}
