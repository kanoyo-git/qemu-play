//! GTK4 `Application` wiring: theme/icon registration, first-run wizard gating,
//! player window launch, and graceful POSIX signal shutdown.

use std::sync::Arc;

use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{Application, CssProvider};
use parking_lot::Mutex;
use qp_core::models::InstanceId;
use qp_qemu::provision::{
    create_sparse_userdata, provision_bliss16_gki61, InitrdPatchConfig, DEFAULT_USERDATA_SIZE_GB,
};
use tracing::{error, info};

use crate::assets::{apply_theme, install_hicolor_app_icon, register_icon_theme};
use crate::player_window::PlayerWindow;
use crate::setup_wizard::show_setup_wizard;
use crate::state::{AppState, AppStateInner, UiEvent};

#[derive(Debug, Clone, Default)]
pub struct LaunchOptions {
    pub instance_id: Option<InstanceId>,
    pub launch_pkg: Option<String>,
    pub open_manager: bool,
    pub force_setup: bool,
    pub provision_only: bool,
    pub auto_start: bool,
    pub no_start: bool,
    pub start_fullscreen: bool,
    pub open_panel: Option<String>,
}

pub fn run_provision(id: Option<InstanceId>) -> i32 {
    let mut inner = match AppStateInner::init(id) {
        Ok(st) => st,
        Err(err) => {
            error!(%err, "failed to initialize QemuPlay state");
            return 1;
        }
    };
    let paths = inner.paths.clone();
    let mut progress = |p: qp_qemu::provision::ProvisionProgress| {
        info!(stage = ?p.stage, artifact = %p.artifact, pct = format!("{:.0}%", p.fraction * 100.0), "provisioning");
    };
    let res = if inner.active_instance().android_api_level == 37 {
        qp_qemu::provision::provision_bliss20_gki612(&paths, &mut progress)
    } else {
        provision_bliss16_gki61(&paths, &InitrdPatchConfig::default(), &mut progress).map(|_| ())
    };
    if let Err(err) = res {
        error!(%err, "provisioning failed");
        return 1;
    }
    let userdata = paths.instance_userdata_file(&inner.active_instance_id);
    if !userdata.is_file() {
        if let Err(err) = create_sparse_userdata(&userdata, DEFAULT_USERDATA_SIZE_GB) {
            error!(%err, "failed to create default userdata image");
            return 1;
        }
    }
    inner.global.first_run_completed = true;
    inner.persist_global();
    info!(userdata = %userdata.display(), "provisioning complete");
    0
}

pub fn run(opts: LaunchOptions) -> i32 {
    let mut inner = match AppStateInner::init(opts.instance_id) {
        Ok(st) => st,
        Err(err) => {
            error!(%err, "failed to initialize QemuPlay state");
            return 1;
        }
    };
    let auto_start = opts.auto_start
        || opts.launch_pkg.is_some()
        || (!opts.no_start && !opts.open_manager && opts.open_panel.is_none());
    inner.pending_launch_pkg = opts.launch_pkg;
    inner.force_setup = opts.force_setup;
    inner.start_manager = opts.open_manager;
    inner.log_info_active();

    let state: AppState = Arc::new(Mutex::new(inner));

    let app = Application::builder()
        .application_id(qp_core::APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let opts_panel = opts.open_panel.clone();
    let start_fullscreen = opts.start_fullscreen;
    let st_activate = Arc::clone(&state);
    app.connect_activate(move |app| {
        if let Some(display) = gdk4::Display::default() {
            let monitors = display.monitors();
            let max_refresh_hz = (0..monitors.n_items())
                .filter_map(|i| monitors.item(i)?.downcast::<gdk4::Monitor>().ok())
                .map(|m| m.refresh_rate())
                .filter(|&mhz| mhz > 0)
                .map(|mhz| (mhz as u32 + 500) / 1000)
                .filter(|&hz| hz >= 60)
                .max();
            let (cache_dir, theme) = {
                let mut st = st_activate.lock();
                if max_refresh_hz.is_some() {
                    st.host_refresh_hz = max_refresh_hz;
                }
                (st.paths.cache_dir.clone(), st.global.theme)
            };
            if let Some(hz) = max_refresh_hz {
                tracing::info!(host_refresh_hz = hz, "detected host display refresh rate");
            }
            install_hicolor_app_icon();
            gtk4::Window::set_default_icon_name("qemuplay");
            register_icon_theme(&display, &cache_dir);
            let provider = CssProvider::new();
            apply_theme(&display, &provider, theme);

            let (needs_setup, open_mgr) = {
                let st = st_activate.lock();
                (
                    st.force_setup
                        || (!st.is_provisioned() && st.active_instance().android_api_level != 37)
                        || !st.global.first_run_completed,
                    st.start_manager,
                )
            };

            let app_clone = app.clone();
            let st_win = Arc::clone(&st_activate);
            let provider_win = provider.clone();
            let open_panel = opts_panel.clone();
            let open_player = move || {
                let pw = PlayerWindow::build(
                    &app_clone,
                    Arc::clone(&st_win),
                    provider_win.clone(),
                    auto_start,
                );
                pw.present();
                if start_fullscreen {
                    let pw_fs = pw.clone();
                    glib::timeout_add_local_once(std::time::Duration::from_millis(300), move || {
                        pw_fs.toggle_fullscreen();
                    });
                }
                if auto_start {
                    let st_boot = Arc::clone(&st_win);
                    glib::timeout_add_local_once(std::time::Duration::from_millis(30), move || {
                        let id = st_boot.lock().active_instance_id.clone();
                        AppStateInner::start_instance_async(st_boot, id);
                    });
                }
                if open_mgr {
                    st_win.lock().emit(UiEvent::OpenMultiInstance);
                }
                if let Some(ref panel) = open_panel {
                    let ev = match panel.as_str() {
                        "settings" => Some(UiEvent::OpenSettings),
                        "display" => Some(UiEvent::OpenSettingsTab(1)),
                        "manager" => Some(UiEvent::OpenMultiInstance),
                        "macros" => Some(UiEvent::OpenMacroManager),
                        "sync" => Some(UiEvent::OpenSyncWindow),
                        "controls" => Some(UiEvent::OpenControlsEditor),
                        "guide" => Some(UiEvent::OpenControlsGuide),
                        "gps" => Some(UiEvent::OpenLocationDialog),
                        "media" => Some(UiEvent::OpenMediaManager),
                        _ => None,
                    };
                    if let Some(ev) = ev {
                        let st_ev = Arc::clone(&st_win);
                        glib::timeout_add_local_once(std::time::Duration::from_millis(600), move || {
                            st_ev.lock().emit(ev);
                        });
                    }
                }
            };

            if needs_setup {
                let _wizard = show_setup_wizard(app, Arc::clone(&st_activate), open_player);
            } else {
                open_player();
            }
        }
    });

    // Graceful SIGINT and SIGTERM teardown so running QEMU VMs never orphan.
    let st_sigint = Arc::clone(&state);
    let app_sigint = app.clone();
    glib::unix_signal_add_local(nix::libc::SIGINT, move || {
        info!("received SIGINT, stopping running instances");
        st_sigint.lock().stop_all_running();
        app_sigint.quit();
        glib::ControlFlow::Break
    });

    let st_sigterm = Arc::clone(&state);
    let app_sigterm = app.clone();
    glib::unix_signal_add_local(nix::libc::SIGTERM, move || {
        info!("received SIGTERM, stopping running instances");
        st_sigterm.lock().stop_all_running();
        app_sigterm.quit();
        glib::ControlFlow::Break
    });

    let exit_code = app.run_with_args::<&str>(&[]);
    state.lock().stop_all_running();
    exit_code.into()
}
