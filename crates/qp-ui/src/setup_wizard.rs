//! Gamer-friendly first-run setup wizard (GPU auto-selection, KVM readiness check,
//! verified BlissOS and GKI provisioning, and one-click launch).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::unbounded;
use gtk4::glib;
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, DropDown, Image, Label,
    Orientation, ProgressBar, Spinner, StringList,
};
use qp_core::i18n::{tr, tr_fmt, Locale};
use qp_core::models::{AndroidVersion, InstanceId};
use qp_core::paths::AppPaths;
use qp_qemu::provision::{
    provision_bliss16_gki61, provision_bliss20_gki612, resolve_a17_kernel_bzimage,
    resolve_kernel_bzimage, BLISS16_ISO, InitrdPatchConfig,
    ProvisionProgress, ProvisionStage,
};

use crate::assets::{icon_image, set_button_icon};
use crate::state::AppState;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckState {
    Ready,
    Working,
    Pending,
}

#[derive(Clone)]
struct ChecklistRow {
    root: GtkBox,
    icon: Image,
    spinner: Spinner,
    label: Label,
}

impl ChecklistRow {
    fn new(text: &str, odd: bool) -> Self {
        let root = GtkBox::new(Orientation::Horizontal, 6);
        root.add_css_class(if odd { "qp-row-odd" } else { "qp-row-even" });
        root.set_valign(Align::Center);

        let icon = icon_image("info", 16);
        icon.set_size_request(18, 18);
        let spinner = Spinner::new();
        spinner.set_size_request(18, 18);
        spinner.set_visible(false);

        let label = Label::new(Some(text));
        label.set_halign(Align::Start);
        label.set_hexpand(true);

        root.append(&icon);
        root.append(&spinner);
        root.append(&label);
        Self {
            root,
            icon,
            spinner,
            label,
        }
    }

    fn set_state(&self, state: CheckState) {
        match state {
            CheckState::Ready => {
                self.spinner.stop();
                self.spinner.set_visible(false);
                set_button_icon(&self.icon, "check");
                self.icon.set_visible(true);
            }
            CheckState::Working => {
                self.icon.set_visible(false);
                self.spinner.set_visible(true);
                self.spinner.start();
            }
            CheckState::Pending => {
                self.spinner.stop();
                self.spinner.set_visible(false);
                set_button_icon(&self.icon, "info");
                self.icon.set_visible(true);
            }
        }
    }
}

pub(crate) fn version_dropdown(locale: Locale, version: AndroidVersion) -> DropDown {
    let dd = DropDown::from_strings(&[tr(locale, "android.13"), tr(locale, "android.17")]);
    dd.set_selected(u32::from(version == AndroidVersion::Android17));
    dd
}

pub(crate) fn selected_version(dd: &DropDown) -> AndroidVersion {
    if dd.selected() == 1 {
        AndroidVersion::Android17
    } else {
        AndroidVersion::Android13
    }
}

pub(crate) fn a17_progress_label(loc: Locale, p: &ProvisionProgress) -> String {
    use qp_qemu::provision::*;
    let asset = match p.artifact.as_str() {
        a if a == BLISS20_ISO.filename => "BlissOS 20.2",
        a if a == TETO_A17_BUNDLE.filename => "Teto A17",
        a if a == EMU_API37_SYSIMG.filename => "NDK API 37",
        a if a == MTG_A17_ZIP.filename => "MindTheGapps 17",
        a if a == BLUEZ.filename => "BlueZ",
        "a17-dual-bridge.img" => return tr(loc, "wizard.a17_bridge").into(),
        "a17-gapps.img" => return tr(loc, "wizard.a17_gapps").into(),
        "initrd-a17-gki612.img" => return tr(loc, "wizard.a17_initrd").into(),
        "system_a17.efs" => return tr(loc, "wizard.a17_extract").into(),
        _ => "GKI 6.12",
    };
    let key = if p.stage == ProvisionStage::Downloading {
        "wizard.a17_download"
    } else {
        "wizard.a17_verify"
    };
    tr_fmt(
        loc,
        key,
        &[
            ("asset", asset),
            ("percent", &format!("{:.0}", p.fraction * 100.0)),
        ],
    )
}

fn file_states_on_disk(paths: &AppPaths, id: &InstanceId, a17: bool) -> (bool, bool, bool) {
    let storage_ready = paths.instance_userdata_file(id).is_file();
    if a17 {
        return (
            paths.a17_system().is_file() && paths.a17_gapps().is_file(),
            resolve_a17_kernel_bzimage(paths).is_file()
                && paths.a17_initrd().is_file()
                && paths.a17_bridge().is_file(),
            storage_ready,
        );
    }
    let runtime = paths.runtime_cache_dir();
    let image_ready = paths.images_dir().join(BLISS16_ISO.filename).is_file()
        || runtime.join("system.efs").is_file();
    let kernel_ready = resolve_kernel_bzimage(paths).is_file()
        && runtime.join("initrd-gki61.img").is_file();
    (image_ready, kernel_ready, storage_ready)
}

fn refresh_checklist(
    paths: &AppPaths,
    id: &InstanceId,
    a17: bool,
    img_row: &ChecklistRow,
    kern_row: &ChecklistRow,
    store_row: &ChecklistRow,
    active_stage: Option<ProvisionStage>,
) {
    let (image_ready, kernel_ready, storage_ready) = file_states_on_disk(paths, id, a17);
    let image_state = match active_stage {
        Some(ProvisionStage::VerifyingCache | ProvisionStage::Downloading) if !image_ready => {
            CheckState::Working
        }
        Some(ProvisionStage::ExtractingIso | ProvisionStage::BuildingGapps) => CheckState::Working,
        _ if image_ready => CheckState::Ready,
        _ => CheckState::Pending,
    };
    let kernel_state = match active_stage {
        Some(ProvisionStage::BuildingInitrd | ProvisionStage::BuildingBridge) => {
            CheckState::Working
        }
        Some(ProvisionStage::VerifyingCache | ProvisionStage::Downloading)
            if image_ready && !kernel_ready =>
        {
            CheckState::Working
        }
        _ if kernel_ready => CheckState::Ready,
        _ => CheckState::Pending,
    };
    let storage_state = if storage_ready {
        CheckState::Ready
    } else {
        CheckState::Pending
    };
    img_row.set_state(image_state);
    kern_row.set_state(kernel_state);
    store_row.set_state(storage_state);
}

enum WizardMsg {
    Progress(ProvisionProgress),
    Done,
    Error { key: &'static str, detail: String },
}

pub fn show_setup_wizard<F>(app: &Application, state: AppState, on_complete: F) -> ApplicationWindow
where
    F: Fn() + 'static,
{
    let win = ApplicationWindow::builder()
        .application(app)
        .default_width(680)
        .default_height(520)
        .resizable(false)
        .build();
    win.add_css_class("qp-window");

    let (initial_locale, kvm_ok, gpu_name, already_ready, paths_clone, id, initial_version) = {
        let st = state.lock();
        let gpu_label = st
            .selected_gpu
            .as_ref()
            .map(|g| g.name.clone())
            .unwrap_or_else(|| tr(st.locale(), "graphics.renderer_software").to_string());
        (
            st.locale(),
            st.host_caps.kvm_accessible,
            gpu_label,
            st.is_provisioned(),
            st.paths.clone(),
            st.active_instance_id.clone(),
            st.active_instance().android_version(),
        )
    };
    win.set_title(Some(tr(initial_locale, "wizard.title")));
    let titlebar_lbl = crate::dialogs::attach_native_titlebar(&win, tr(initial_locale, "wizard.title"), true);

    let root = GtkBox::new(Orientation::Vertical, 8);
    root.set_margin_start(28);
    root.set_margin_end(28);
    root.set_margin_top(10);
    root.set_margin_bottom(12);

    // Header row: emblem, subtitle, language selector (title lives in native CSD titlebar).
    let header = GtkBox::new(Orientation::Horizontal, 14);
    header.append(&icon_image("qemuplay-dark", 44));

    let title_col = GtkBox::new(Orientation::Vertical, 2);
    title_col.set_hexpand(true);
    title_col.set_valign(Align::Center);
    let sub_lbl = Label::new(Some(tr(initial_locale, "wizard.subtitle")));
    sub_lbl.add_css_class("qp-muted");
    sub_lbl.set_halign(Align::Start);
    sub_lbl.set_wrap(true);
    title_col.append(&sub_lbl);
    header.append(&title_col);

    let lang_items = StringList::new(&[Locale::EnUs.native_name(), Locale::RuRu.native_name()]);
    let lang_dropdown = DropDown::new(Some(lang_items), gtk4::Expression::NONE);
    lang_dropdown.set_selected(match initial_locale {
        Locale::EnUs => 0,
        Locale::RuRu => 1,
    });
    lang_dropdown.set_valign(Align::Center);
    header.append(&lang_dropdown);
    root.append(&header);

    // Hardware check card (KVM + CPU/RAM + GPU).
    let hw_card = GtkBox::new(Orientation::Vertical, 5);
    hw_card.add_css_class("qp-card");

    let hw_heading = Label::new(Some(tr(initial_locale, "wizard.step_hardware")));
    hw_heading.add_css_class("qp-section-heading");
    hw_heading.set_halign(Align::Start);
    hw_card.append(&hw_heading);

    let kvm_banner = GtkBox::new(Orientation::Horizontal, 10);
    kvm_banner.add_css_class(if kvm_ok { "qp-banner-success" } else { "qp-banner-warn" });
    kvm_banner.append(&icon_image(if kvm_ok { "check" } else { "warning" }, 18));
    let kvm_lbl = Label::new(Some(tr(
        initial_locale,
        if kvm_ok {
            "wizard.kvm_ok"
        } else {
            "wizard.kvm_missing"
        },
    )));
    kvm_lbl.set_wrap(true);
    kvm_lbl.set_halign(Align::Start);
    kvm_banner.append(&kvm_lbl);
    hw_card.append(&kvm_banner);

    let kvm_guide = Label::new(Some(tr(initial_locale, "gate.kvm_unavailable_body")));
    kvm_guide.add_css_class("qp-muted");
    kvm_guide.set_wrap(true);
    kvm_guide.set_halign(Align::Start);
    kvm_guide.set_visible(!kvm_ok);
    hw_card.append(&kvm_guide);

    let gpu_row = GtkBox::new(Orientation::Horizontal, 10);
    gpu_row.set_margin_top(4);
    gpu_row.append(&icon_image("info", 18));
    let gpu_col = GtkBox::new(Orientation::Vertical, 2);
    let gpu_lbl = Label::new(Some(&tr_fmt(
        initial_locale,
        "wizard.gpu_selected",
        &[("gpu", &gpu_name)],
    )));
    gpu_lbl.set_halign(Align::Start);
    let gpu_note = Label::new(Some(tr(initial_locale, "wizard.gpu_auto_note")));
    gpu_note.add_css_class("qp-muted");
    gpu_note.set_wrap(true);
    gpu_note.set_halign(Align::Start);
    gpu_col.append(&gpu_lbl);
    gpu_col.append(&gpu_note);
    gpu_row.append(&gpu_col);
    hw_card.append(&gpu_row);

    root.append(&hw_card);

    // Provisioning card.
    let sys_card = GtkBox::new(Orientation::Vertical, 5);
    sys_card.add_css_class("qp-card");
    sys_card.set_vexpand(true);

    let sys_heading = Label::new(Some(tr(initial_locale, "wizard.download_title")));
    sys_heading.add_css_class("qp-section-heading");
    sys_heading.set_halign(Align::Start);
    let sys_desc = Label::new(Some(tr(initial_locale, "wizard.download_desc")));
    sys_desc.add_css_class("qp-muted");
    sys_desc.set_wrap(true);
    sys_desc.set_halign(Align::Start);
    let os = version_dropdown(initial_locale, initial_version);
    let unlocked = !paths_clone.instance_userdata_file(&id).exists();
    os.set_sensitive(unlocked);
    if !unlocked {
        os.set_tooltip_text(Some(tr(initial_locale, "wizard.a17_locked")));
    }
    let heading_row = GtkBox::new(Orientation::Horizontal, 8);
    sys_heading.set_hexpand(true);
    heading_row.append(&sys_heading);
    heading_row.append(&os);
    sys_card.append(&heading_row);
    sys_card.append(&sys_desc);

    let progress_bar = ProgressBar::new();
    progress_bar.set_show_text(false);
    progress_bar.set_fraction(if already_ready { 1.0 } else { 0.0 });
    if !already_ready {
        progress_bar.add_css_class("qp-progress-zero");
    }
    progress_bar.set_margin_top(6);
    sys_card.append(&progress_bar);

    let status_lbl = Label::new(Some(tr(
        initial_locale,
        if already_ready {
            "wizard.ready_title"
        } else {
            "wizard.step_system"
        },
    )));
    status_lbl.set_halign(Align::Start);
    status_lbl.add_css_class("qp-tabular");
    sys_card.append(&status_lbl);

    let err_banner = GtkBox::new(Orientation::Horizontal, 8);
    err_banner.add_css_class("qp-banner-error");
    err_banner.set_visible(false);
    err_banner.append(&icon_image("error", 18));
    let err_lbl = Label::new(None);
    err_lbl.set_wrap(true);
    err_lbl.set_halign(Align::Start);
    err_banner.append(&err_lbl);
    sys_card.append(&err_banner);

    let ready_desc_key = if unlocked {
        "wizard.storage_pending"
    } else {
        "wizard.ready_desc"
    };
    let ready_desc = Label::new(Some(tr(initial_locale, ready_desc_key)));
    ready_desc.add_css_class("qp-muted");
    ready_desc.set_wrap(true);
    ready_desc.set_halign(Align::Start);
    ready_desc.set_visible(already_ready);
    sys_card.append(&ready_desc);

    let checklist = GtkBox::new(Orientation::Horizontal, 4);
    checklist.set_margin_top(6);
    let img_row = ChecklistRow::new(tr(initial_locale, "wizard.check_image"), true);
    let kern_row = ChecklistRow::new(tr(initial_locale, "wizard.check_kernel"), true);
    let store_row = ChecklistRow::new(tr(initial_locale, "wizard.check_storage"), true);

    checklist.append(&img_row.root);
    checklist.append(&kern_row.root);
    checklist.append(&store_row.root);
    sys_card.append(&checklist);

    root.append(&sys_card);

    // Footer action bar.
    let footer = GtkBox::new(Orientation::Horizontal, 10);
    footer.set_halign(Align::End);

    let download_btn = Button::with_label(tr(initial_locale, "wizard.download_btn"));
    download_btn.add_css_class(if already_ready {
        "qp-btn-secondary"
    } else {
        "qp-btn-primary"
    });
    download_btn.set_visible(!already_ready);

    let launch_btn = Button::with_label(tr(initial_locale, "wizard.launch_btn"));
    launch_btn.add_css_class(if already_ready {
        "qp-btn-primary"
    } else {
        "qp-btn-secondary"
    });
    launch_btn.set_sensitive(already_ready);

    footer.append(&download_btn);
    footer.append(&launch_btn);
    root.append(&footer);

    win.set_child(Some(&root));

    let busy = Rc::new(Cell::new(false));

    let on_complete_rc = Rc::new(on_complete);
    let last_err_key: Rc<RefCell<Option<&'static str>>> = Rc::new(RefCell::new(None));

    let refresh_version = {
        let st = Arc::clone(&state);
        let id = id.clone();

        let desc = sys_desc.clone();
        let ready_desc = ready_desc.clone();
        let status = status_lbl.clone();
        let progress = progress_bar.clone();
        let download = download_btn.clone();
        let launch = launch_btn.clone();
        let image = img_row.clone();
        let kernel = kern_row.clone();
        let storage = store_row.clone();
        let banner = err_banner.clone();
        let err_key = Rc::clone(&last_err_key);
        let refresh: Rc<dyn Fn(&DropDown)> = Rc::new(move |dd| {
            let version = selected_version(dd);
            let a17 = version == AndroidVersion::Android17;
            let st = st.lock();
            let loc = st.locale();
            let ok = st.is_provisioned_for(version.api_level());
            *err_key.borrow_mut() = None;
            download.set_label(tr(loc, "wizard.download_btn"));
            banner.set_visible(false);
            image.label.set_text(tr(
                loc,
                if a17 {
                    "wizard.a17_image"
                } else {
                    "wizard.check_image"
                },
            ));
            kernel.label.set_text(tr(
                loc,
                if a17 {
                    "wizard.a17_kernel"
                } else {
                    "wizard.check_kernel"
                },
            ));
            desc.set_text(tr(
                loc,
                if a17 {
                    "android.arm64"
                } else {
                    "wizard.download_desc"
                },
            ));
            refresh_checklist(&st.paths, &id, a17, &image, &kernel, &storage, None);
            ready_desc.set_visible(ok);
            status.set_text(tr(
                loc,
                if ok {
                    "wizard.ready_title"
                } else {
                    "wizard.step_system"
                },
            ));
            progress.set_fraction(if ok { 1.0 } else { 0.0 });
            if ok {
                progress.remove_css_class("qp-progress-zero");
            } else {
                progress.add_css_class("qp-progress-zero");
            }
            download.set_visible(!ok);
            download.remove_css_class("qp-btn-secondary");
            download.add_css_class("qp-btn-primary");
            launch.set_sensitive(ok);
            launch.remove_css_class(if ok {
                "qp-btn-secondary"
            } else {
                "qp-btn-primary"
            });
            launch.add_css_class(if ok {
                "qp-btn-primary"
            } else {
                "qp-btn-secondary"
            });
        });
        refresh(&os);
        let on_version = Rc::clone(&refresh);
        os.connect_selected_notify(move |dd| on_version(dd));
        refresh
    };

    // Live locale switching right on the setup wizard.
    {
        let st_lang = Arc::clone(&state);
        let win_ref = win.clone();
        let title_lbl = titlebar_lbl.clone();
        let sub_lbl = sub_lbl.clone();
        let hw_heading = hw_heading.clone();
        let kvm_lbl = kvm_lbl.clone();
        let kvm_guide = kvm_guide.clone();
        let gpu_lbl = gpu_lbl.clone();
        let gpu_note = gpu_note.clone();
        let gpu_name = gpu_name.clone();
        let sys_heading = sys_heading.clone();
        let sys_desc = sys_desc.clone();

        let ready_desc = ready_desc.clone();
        let img_lbl = img_row.label.clone();
        let kern_lbl = kern_row.label.clone();
        let store_lbl = store_row.label.clone();
        let download_btn = download_btn.clone();
        let launch_btn = launch_btn.clone();
        let err_lbl = err_lbl.clone();

        let err_key_ref = Rc::clone(&last_err_key);

        let os = os.clone();
        let busy = Rc::clone(&busy);
        lang_dropdown.connect_selected_notify(move |dd| {
            let loc = if dd.selected() == 1 {
                Locale::RuRu
            } else {
                Locale::EnUs
            };
            st_lang.lock().set_locale(loc);
            win_ref.set_title(Some(tr(loc, "wizard.title")));
            title_lbl.set_text(tr(loc, "wizard.title"));
            sub_lbl.set_text(tr(loc, "wizard.subtitle"));
            hw_heading.set_text(tr(loc, "wizard.step_hardware"));
            kvm_lbl.set_text(tr(
                loc,
                if kvm_ok {
                    "wizard.kvm_ok"
                } else {
                    "wizard.kvm_missing"
                },
            ));
            kvm_guide.set_text(tr(loc, "gate.kvm_unavailable_body"));
            gpu_lbl.set_text(&tr_fmt(loc, "wizard.gpu_selected", &[("gpu", &gpu_name)]));
            gpu_note.set_text(tr(loc, "wizard.gpu_auto_note"));
            sys_heading.set_text(tr(loc, "wizard.download_title"));
            let a17 = selected_version(&os) == AndroidVersion::Android17;
            if !unlocked {
                os.set_tooltip_text(Some(tr(loc, "wizard.a17_locked")));
            }
            sys_desc.set_text(tr(
                loc,
                if a17 {
                    "android.arm64"
                } else {
                    "wizard.download_desc"
                },
            ));
            ready_desc.set_text(tr(loc, ready_desc_key));
            img_lbl.set_text(tr(
                loc,
                if a17 {
                    "wizard.a17_image"
                } else {
                    "wizard.check_image"
                },
            ));
            kern_lbl.set_text(tr(
                loc,
                if a17 {
                    "wizard.a17_kernel"
                } else {
                    "wizard.check_kernel"
                },
            ));
            store_lbl.set_text(tr(loc, "wizard.check_storage"));
            download_btn.set_label(tr(
                loc,
                if err_key_ref.borrow().is_some() {
                    "common.retry"
                } else {
                    "wizard.download_btn"
                },
            ));
            launch_btn.set_label(tr(loc, "wizard.launch_btn"));
            if !busy.get() && err_key_ref.borrow().is_none() {
                refresh_version(&os);
            }
            if let Some(k) = *err_key_ref.borrow() {
                err_lbl.set_text(tr(loc, k));
            }
        });
    }

    // Download & verify worker.
    {
        let st_dl = Arc::clone(&state);
        let busy_flag = Rc::clone(&busy);

        let download_btn_ref = download_btn.clone();
        let launch_btn_ref = launch_btn.clone();
        let progress_ref = progress_bar.clone();
        let status_ref = status_lbl.clone();
        let err_banner_ref = err_banner.clone();
        let err_lbl_ref = err_lbl.clone();
        let ready_desc_ref = ready_desc.clone();
        let img_row_dl = img_row.clone();
        let kern_row_dl = kern_row.clone();
        let store_row_dl = store_row.clone();
        let err_key_ref = Rc::clone(&last_err_key);
        let paths = paths_clone.clone();

        let os = os.clone();
        download_btn.connect_clicked(move |_| {
            if busy_flag.replace(true) {
                return;
            }
            let a17 = selected_version(&os) == AndroidVersion::Android17;
            os.set_sensitive(false);
            let os_poll = os.clone();
            let id = id.clone();
            download_btn_ref.set_sensitive(false);
            err_banner_ref.set_visible(false);
            *err_key_ref.borrow_mut() = None;
            refresh_checklist(
                &paths,
                &id,
                a17,
                &img_row_dl,
                &kern_row_dl,
                &store_row_dl,
                Some(ProvisionStage::VerifyingCache),
            );

            let (tx, rx) = unbounded::<WizardMsg>();
            let paths_worker = paths.clone();
            if let Err(err) = thread::Builder::new()
                .name("qp-provision".to_string())
                .spawn(move || {
                    let mut last_emit = Instant::now() - Duration::from_secs(1);

                    let mut progress = |prog: ProvisionProgress| {
                            let now = Instant::now();
                            if prog.stage == ProvisionStage::Downloading
                                && now.duration_since(last_emit) < Duration::from_millis(80)
                                && prog.fraction < 0.999
                            {
                                return;
                            }
                            last_emit = now;
                            let _ = tx.send(WizardMsg::Progress(prog));
                    };
                    let res = if a17 {
                        provision_bliss20_gki612(&paths_worker, &mut progress)
                    } else {
                        provision_bliss16_gki61(
                            &paths_worker,
                            &InitrdPatchConfig::default(),
                            &mut progress,
                        )
                        .map(|_| ())
                    };
                    match res {
                        Ok(_) => {
                            let _ = tx.send(WizardMsg::Done);
                        }
                        Err(err) => {
                            let key = match err {
                                qp_qemu::QemuError::ChecksumMismatch { .. }
                                | qp_qemu::QemuError::SizeMismatch { .. } => "wizard.hash_mismatch",
                                qp_qemu::QemuError::DownloadFailed { .. } => "wizard.network_error",
                                _ => err.i18n_key(),
                            };
                            let _ = tx.send(WizardMsg::Error {
                                key,
                                detail: err.to_string(),
                            });
                        }
                    }
                })
            {
                busy_flag.set(false);
                os.set_sensitive(unlocked);
                err_lbl_ref.set_text(&err.to_string());
                err_banner_ref.set_visible(true);
                download_btn_ref.set_sensitive(true);
                return;
            }

            let st_poll = Arc::clone(&st_dl);
            let busy_poll = Rc::clone(&busy_flag);

            let dl_btn = download_btn_ref.clone();
            let ln_btn = launch_btn_ref.clone();
            let pbar = progress_ref.clone();
            let slbl = status_ref.clone();
            let eban = err_banner_ref.clone();
            let elbl = err_lbl_ref.clone();
            let rdesc = ready_desc_ref.clone();
            let irow = img_row_dl.clone();
            let krow = kern_row_dl.clone();
            let srow = store_row_dl.clone();
            let paths_poll = paths.clone();
            let ekey = Rc::clone(&err_key_ref);

            let mut speed_prev_bytes = 0u64;
            let mut speed_prev_time = Instant::now();
            let mut last_speed = String::from("0 MB/s");

            glib::timeout_add_local(Duration::from_millis(50), move || {
                let loc = st_poll.lock().locale();
                while let Ok(msg) = rx.try_recv() {
                    match msg {
                        WizardMsg::Progress(p) => {
                            if a17 && p.stage == ProvisionStage::Completed {
                                continue;
                            }
                            refresh_checklist(
                                &paths_poll,
                                &id,
                                a17,
                                &irow,
                                &krow,
                                &srow,
                                Some(p.stage),
                            );
                            match p.stage {
                                ProvisionStage::VerifyingCache => {
                                    pbar.remove_css_class("qp-progress-zero");
                                    pbar.pulse();
                                    slbl.set_text(tr(loc, "wizard.verifying"));
                                }
                                ProvisionStage::Downloading => {
                                    if p.fraction <= 0.001 {
                                        pbar.add_css_class("qp-progress-zero");
                                    } else {
                                        pbar.remove_css_class("qp-progress-zero");
                                    }
                                    pbar.set_fraction(p.fraction.clamp(0.0, 1.0) as f64);
                                    let now = Instant::now();
                                    let dt = now.duration_since(speed_prev_time).as_secs_f64();
                                    if p.downloaded_bytes < speed_prev_bytes {
                                        speed_prev_bytes = 0;
                                        speed_prev_time = now;
                                        last_speed = String::from("0 MB/s");
                                    } else if dt >= 0.4 {
                                        let mbps = (p.downloaded_bytes - speed_prev_bytes) as f64
                                            / (1024.0 * 1024.0)
                                            / dt;
                                        last_speed = format!("{mbps:.1} MB/s");
                                        speed_prev_bytes = p.downloaded_bytes;
                                        speed_prev_time = now;
                                    }
                                    let pct = format!("{:.0}", (p.fraction * 100.0).clamp(0.0, 100.0));
                                    slbl.set_text(&tr_fmt(
                                        loc,
                                        "wizard.download_progress",
                                        &[("percent", &pct), ("speed", &last_speed)],
                                    ));
                                }
                                ProvisionStage::ExtractingIso => {
                                    pbar.remove_css_class("qp-progress-zero");
                                    pbar.pulse();
                                    slbl.set_text(&format!("{} (system.efs)", tr(loc, "wizard.verifying")));
                                }
                                ProvisionStage::BuildingBridge
                                | ProvisionStage::BuildingGapps
                                | ProvisionStage::BuildingInitrd => {
                                    pbar.remove_css_class("qp-progress-zero");
                                    pbar.pulse();
                                    slbl.set_text(&format!("{} (initrd)", tr(loc, "wizard.verifying")));
                                }
                                ProvisionStage::Completed => {
                                    pbar.remove_css_class("qp-progress-zero");
                                    pbar.set_fraction(1.0);
                                    slbl.set_text(tr(loc, "wizard.ready_title"));
                                }
                            }
                            if a17 {
                                slbl.set_text(&a17_progress_label(loc, &p));
                            }
                        }
                        WizardMsg::Done => {
                            busy_poll.set(false);
                            os_poll.set_sensitive(unlocked);

                            pbar.remove_css_class("qp-progress-zero");
                            pbar.set_fraction(1.0);
                            slbl.set_text(tr(loc, "wizard.ready_title"));
                            rdesc.set_visible(true);
                            refresh_checklist(&paths_poll, &id, a17, &irow, &krow, &srow, None);
                            dl_btn.remove_css_class("qp-btn-primary");
                            dl_btn.add_css_class("qp-btn-secondary");
                            dl_btn.set_visible(false);
                            ln_btn.remove_css_class("qp-btn-secondary");
                            ln_btn.add_css_class("qp-btn-primary");
                            ln_btn.set_sensitive(true);
                            return glib::ControlFlow::Break;
                        }
                        WizardMsg::Error { key, detail } => {
                            tracing::warn!(%detail, "setup provisioning failed");
                            busy_poll.set(false);
                            os_poll.set_sensitive(unlocked);
                            refresh_checklist(&paths_poll, &id, a17, &irow, &krow, &srow, None);
                            *ekey.borrow_mut() = Some(key);
                            elbl.set_text(tr(loc, key));
                            eban.set_visible(true);
                            dl_btn.set_sensitive(true);
                            dl_btn.set_label(tr(loc, "common.retry"));
                            return glib::ControlFlow::Break;
                        }
                    }
                }
                glib::ControlFlow::Continue
            });
        });
    }

    // Launch button saves first_run_completed and hands off to the main player window.
    {
        let st_launch = Arc::clone(&state);
        let win_close = win.clone();
        let cb = Rc::clone(&on_complete_rc);
        launch_btn.connect_clicked(move |_| {
            {
                let mut st = st_launch.lock();
                let version = selected_version(&os);
                if version != st.active_instance().android_version() {
                    if st
                        .paths
                        .instance_userdata_file(&st.active_instance_id)
                        .exists()
                    {
                        err_lbl.set_text(tr(st.locale(), "wizard.a17_locked"));
                        err_banner.set_visible(true);
                        return;
                    }
                    let inst = st
                        .active_instance()
                        .clone()
                        .for_android_version(version, st.selected_gpu.is_some());
                    if let Err(err) = crate::state::save_instance_settings(&st.paths, &inst) {
                        err_lbl.set_text(&err);
                        err_banner.set_visible(true);
                        return;
                    }
                    *st.active_instance_mut() = inst;
                }
                st.global.first_run_completed = true;
                st.persist_global();
            }
            cb();
            win_close.close();
        });
    }

    win.present();
    win
}
