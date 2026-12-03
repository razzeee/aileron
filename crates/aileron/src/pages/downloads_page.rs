use std::collections::{HashMap, HashSet};
use std::{cell::Cell, rc::Rc};

use aileron_varlink::aileron_Models::InstallStatus;
use gtk4::pango;
use gtk4::prelude::*;
use gtk4::{Box, Button, Label, ListBox, Orientation, ProgressBar, Spinner};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, AlertDialog, PreferencesGroup, PreferencesPage};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};

use super::{RefreshGeneration, format_duration, format_speed, install_is_terminal_status};

pub struct DownloadsPage {
    pending_installs: Vec<Option<String>>,
}

#[derive(Debug)]
pub enum DownloadsMsg {
    Refresh,
    InstallStarted(Option<String>),
    InstallFinished(Option<String>),
}

pub struct DownloadsWidgets {
    list_box: ListBox,
    group: PreferencesGroup,
    refresh: RefreshGeneration,
    retries: Rc<Cell<u8>>,
}

impl SimpleComponent for DownloadsPage {
    type Init = ();
    type Input = DownloadsMsg;
    type Output = ();
    type Widgets = DownloadsWidgets;
    type Root = PreferencesPage;

    fn init_root() -> Self::Root {
        PreferencesPage::new()
    }

    fn init(
        (): Self::Init,
        page: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let (group, list_box) = build_page(&page, sender.clone());
        page.connect_map(move |_| sender.input(DownloadsMsg::Refresh));
        let model = DownloadsPage {
            pending_installs: Vec::new(),
        };
        let widgets = DownloadsWidgets {
            group,
            list_box,
            refresh: RefreshGeneration::default(),
            retries: Rc::default(),
        };
        ComponentParts { model, widgets }
    }

    fn update(&mut self, message: Self::Input, _: ComponentSender<Self>) {
        match message {
            DownloadsMsg::InstallStarted(profile) => self.pending_installs.push(profile),
            DownloadsMsg::InstallFinished(profile) => {
                if let Some(i) = self.pending_installs.iter().position(|p| *p == profile) {
                    self.pending_installs.remove(i);
                }
            }
            DownloadsMsg::Refresh => {}
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _: ComponentSender<Self>) {
        let refresh = widgets.refresh.clone();
        let generation = refresh.begin();
        let list = widgets.list_box.clone();
        let pending = self.pending_installs.clone();
        widgets
            .group
            .set_description(Some(if pending.contains(&None) {
                "Installing from URL. Download and runtime progress appear below."
            } else {
                "Active profile installs, model artifact downloads, and runtime image pulls."
            }));
        let retries = widgets.retries.clone();
        glib::spawn_future_local(async move {
            let mut runtime_ids = HashMap::new();
            while list.is_mapped() && refresh.is_current(generation) {
                let result = gio::spawn_blocking(move || {
                    let installs = load_installs();
                    if let Ok(installs) = &installs
                        && runtime_ids.is_empty()
                        && installs.iter().any(|i| is_runtime_download(&i.profile_id))
                        && installs.iter().any(|i| {
                            is_runtime_setup_status(&i.status)
                                && !is_runtime_download(&i.profile_id)
                        })
                    {
                        runtime_ids = catalog_profile_runtime_ids();
                    }
                    (installs, runtime_ids)
                })
                .await;
                if !list.is_mapped() || !refresh.is_current(generation) {
                    return;
                }
                let (installs, ids) = result.unwrap_or_else(|_| {
                    (Err("Download status task failed.".into()), HashMap::new())
                });
                runtime_ids = ids;
                let active = installs
                    .as_ref()
                    .is_ok_and(|rows| rows.iter().any(|row| !install_is_terminal(row)));
                if active {
                    retries.set(15);
                }
                let keep_polling = !pending.is_empty() || active || retries.get() > 0;
                if !active {
                    retries.set(retries.get().saturating_sub(1));
                }
                render_downloads(&list, installs, &runtime_ids, &pending);
                if !keep_polling {
                    return;
                }
                glib::timeout_future_seconds(2).await;
            }
        });
    }
}

fn build_page(
    page: &PreferencesPage,
    sender: ComponentSender<DownloadsPage>,
) -> (PreferencesGroup, ListBox) {
    let group = PreferencesGroup::new();
    group.set_title("Downloads");
    let refresh = Button::builder()
        .icon_name("view-refresh-symbolic")
        .tooltip_text("Refresh downloads")
        .css_classes(["flat"])
        .build();
    refresh.connect_clicked(move |_| sender.input(DownloadsMsg::Refresh));
    group.set_header_suffix(Some(&refresh));

    let list_box = ListBox::new();
    list_box.set_selection_mode(gtk4::SelectionMode::None);
    list_box.add_css_class("boxed-list");

    group.add(&list_box);
    page.add(&group);
    (group, list_box)
}

pub(super) fn load_installs() -> Result<Vec<InstallStatus>, String> {
    use aileron_varlink::aileron_Models::VarlinkClientInterface;
    aileron_ipc::client::connect_with_timeout(std::time::Duration::from_secs(3))
        .map_err(|e| e.to_string())
        .and_then(|conn| {
            let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
            client
                .list_installs()
                .call()
                .map(|reply| reply.installs)
                .map_err(|e| e.to_string())
        })
}

fn render_downloads(
    list: &ListBox,
    installs: Result<Vec<InstallStatus>, String>,
    profile_runtime_ids: &HashMap<String, String>,
    pending: &[Option<String>],
) {
    clear_list(list);
    for profile in pending
        .iter()
        .flatten()
        .collect::<std::collections::BTreeSet<_>>()
    {
        if installs.as_ref().is_ok_and(|rows| {
            rows.iter()
                .any(|row| row.profile_id == *profile && !install_is_terminal(row))
        }) {
            continue;
        }
        let row = ActionRow::new();
        row.set_title("Preparing profile installation…");
        row.set_subtitle(profile);
        list.append(&row);
    }
    let installs = match installs {
        Ok(installs) => installs,
        Err(reason) => {
            let row = ActionRow::new();
            row.set_title("Downloads unavailable");
            row.set_subtitle(&reason);
            list.append(&row);
            return;
        }
    };

    let installs = installs
        .into_iter()
        .filter(|install| install.status != "Completed")
        .collect::<Vec<_>>();

    if installs.is_empty() && pending.is_empty() {
        let row = ActionRow::new();
        row.set_title("No active downloads");
        row.set_subtitle(
            "Install and runtime image progress appears here while downloads are running.",
        );
        list.append(&row);
        return;
    }

    let (profile_installs, runtime_installs): (Vec<_>, Vec<_>) = installs
        .into_iter()
        .partition(|install| !is_runtime_download(&install.profile_id));

    let mut grouped_runtime_downloads = HashSet::new();

    for install in &profile_installs {
        list.append(&profile_download_row(install, None, None));
        for runtime_install in
            matching_runtime_installs(install, &runtime_installs, profile_runtime_ids)
        {
            grouped_runtime_downloads.insert(runtime_install.profile_id.clone());
            list.append(&runtime_setup_row(runtime_install, true));
        }
    }
    for install in &runtime_installs {
        if !grouped_runtime_downloads.contains(&install.profile_id) {
            list.append(&runtime_setup_row(install, false));
        }
    }
}

fn profile_download_row(
    install: &InstallStatus,
    runtime_install: Option<&InstallStatus>,
    window: Option<gtk4::Window>,
) -> Box {
    let row = Box::new(Orientation::Horizontal, 12);
    row.set_margin_top(10);
    row.set_margin_bottom(10);
    row.set_margin_start(12);
    row.set_margin_end(12);

    let details = Box::new(Orientation::Vertical, 6);
    details.set_hexpand(true);
    details.set_halign(gtk4::Align::Fill);

    let title = Label::new(Some(&download_title(&install.profile_id)));
    configure_download_label(&title, 48);
    title.add_css_class("heading");

    let subtitle = Label::new(Some(&download_subtitle(
        install.bytes_pulled,
        install.total_bytes,
        install.bytes_per_second,
        install.eta_seconds,
        &install.status,
        install.cancel_requested,
        runtime_install,
    )));
    configure_download_label(&subtitle, 64);
    subtitle.add_css_class("dim-label");

    details.append(&title);
    details.append(&subtitle);
    if let Some(runtime_install) = runtime_install
        && runtime_install.total_bytes > 0
    {
        let progress = ProgressBar::new();
        progress.set_hexpand(true);
        progress.set_fraction(
            (runtime_install.bytes_pulled as f64 / runtime_install.total_bytes as f64)
                .clamp(0.0, 1.0),
        );
        details.append(&progress);
    } else if install.total_bytes > 0 && !is_runtime_setup_status(&install.status) {
        let progress = ProgressBar::new();
        progress.set_hexpand(true);
        progress.set_fraction(
            (install.bytes_pulled as f64 / install.total_bytes as f64).clamp(0.0, 1.0),
        );
        details.append(&progress);
    }
    row.append(&details);

    let runtime_is_indeterminate = runtime_install
        .map(|runtime_install| runtime_install.total_bytes <= 0)
        .unwrap_or(false);
    if ((install.total_bytes <= 0 || is_runtime_setup_status(&install.status))
        || runtime_is_indeterminate)
        && !install_is_terminal(install)
    {
        let spinner = Spinner::new();
        spinner.set_valign(gtk4::Align::Center);
        spinner.start();
        row.append(&spinner);
    }

    if install_is_terminal(install) {
        return row;
    }

    let cancel = Button::with_label("Cancel download");
    cancel.set_valign(gtk4::Align::Center);
    cancel.set_sensitive(!install.cancel_requested);
    let profile_id = install.profile_id.clone();
    cancel.connect_clicked(move |btn| {
        let window = window
            .clone()
            .or_else(|| btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok()));
        confirm_cancel_install(&profile_id, window);
    });
    row.append(&cancel);
    row
}

fn runtime_setup_row(install: &InstallStatus, grouped: bool) -> Box {
    let row = Box::new(Orientation::Horizontal, 12);
    row.set_margin_top(if grouped { 6 } else { 8 });
    row.set_margin_bottom(10);
    row.set_margin_start(if grouped { 54 } else { 12 });
    row.set_margin_end(12);

    let fraction = runtime_progress_fraction(install);
    if fraction.is_none() && !install_is_terminal(install) {
        let spinner = Spinner::new();
        spinner.set_valign(gtk4::Align::Center);
        spinner.start();
        row.append(&spinner);
    }

    let details = Box::new(Orientation::Vertical, 5);
    details.set_hexpand(true);
    details.set_halign(gtk4::Align::Fill);

    let title = Label::new(Some(&runtime_setup_title(install)));
    configure_download_label(&title, 48);
    if !grouped {
        title.add_css_class("heading");
    }

    let subtitle = Label::new(Some(&runtime_detail_line(install)));
    configure_download_label(&subtitle, 64);
    subtitle.add_css_class("dim-label");

    details.append(&title);
    details.append(&subtitle);

    if let Some(text) = runtime_progress_text(install) {
        let progress_label = Label::new(Some(&text));
        configure_download_label(&progress_label, 64);
        progress_label.add_css_class("dim-label");
        details.append(&progress_label);
    }
    if let Some(fraction) = fraction {
        let progress = ProgressBar::new();
        progress.set_hexpand(true);
        progress.set_fraction(fraction);
        details.append(&progress);
    }

    row.append(&details);
    row
}

fn configure_download_label(label: &Label, max_width_chars: i32) {
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_halign(gtk4::Align::Fill);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_max_width_chars(max_width_chars);
}

fn download_title(id: &str) -> String {
    id.strip_prefix("runtime:")
        .map(runtime_title)
        .unwrap_or_else(|| id.to_string())
}

fn runtime_title(image_ref: &str) -> String {
    format!("Runtime environment: {}", runtime_name(image_ref))
}

fn is_runtime_download(id: &str) -> bool {
    id.starts_with("runtime:")
}

fn matching_runtime_installs<'a>(
    profile_install: &InstallStatus,
    runtime_installs: &'a [InstallStatus],
    profile_runtime_ids: &HashMap<String, String>,
) -> Vec<&'a InstallStatus> {
    if !is_runtime_setup_status(&profile_install.status) {
        return Vec::new();
    }
    let Some(runtime_id) = profile_runtime_ids.get(&profile_install.profile_id) else {
        return Vec::new();
    };

    runtime_installs
        .iter()
        .filter(|install| {
            runtime_download_runtime_id(&install.profile_id).as_deref() == Some(runtime_id.as_str())
        })
        .collect()
}

fn install_is_terminal(install: &InstallStatus) -> bool {
    install_is_terminal_status(&install.status)
}

fn download_subtitle(
    bytes_pulled: i64,
    total_bytes: i64,
    bytes_per_second: i64,
    eta_seconds: i64,
    status: &str,
    cancelling: bool,
    runtime_install: Option<&InstallStatus>,
) -> String {
    if status.starts_with("Failed:") {
        return status.to_string();
    }
    if let Some(runtime_install) = runtime_install {
        return if cancelling {
            "Cancelling runtime setup".to_string()
        } else {
            runtime_profile_subtitle(runtime_install)
        };
    }
    if is_runtime_setup_status(status) {
        return if cancelling {
            "Cancelling runtime setup".to_string()
        } else {
            "Setting up runtime environment before model download".to_string()
        };
    }

    let prefix = if cancelling { "Cancelling" } else { status };
    let speed = if bytes_per_second > 0 {
        format!(" · {}", format_speed(bytes_per_second))
    } else {
        " · speed calculating".to_string()
    };
    let eta = if eta_seconds >= 0 {
        format!(" · {} left", format_duration(eta_seconds))
    } else {
        String::new()
    };
    if total_bytes > 0 {
        format!(
            "{} · {:.1} / {:.1} GB{}{}",
            prefix,
            bytes_pulled as f64 / 1_000_000_000.0,
            total_bytes as f64 / 1_000_000_000.0,
            speed,
            eta,
        )
    } else {
        format!("{prefix} · size unknown{speed}")
    }
}

fn runtime_profile_subtitle(install: &InstallStatus) -> String {
    let title = runtime_setup_title(install);
    match runtime_progress_text(install) {
        Some(progress) => format!("{title} · {progress}"),
        None => title,
    }
}

fn runtime_is_pulling(install: &InstallStatus) -> bool {
    !install.cancel_requested && runtime_phase(&install.status) == "Pulling"
}

fn runtime_progress_fraction(install: &InstallStatus) -> Option<f64> {
    (runtime_is_pulling(install) && install.total_bytes > 0)
        .then(|| (install.bytes_pulled as f64 / install.total_bytes as f64).clamp(0.0, 1.0))
}

fn format_bytes(bytes: i64) -> String {
    let bytes = bytes.max(0);
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.1} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

fn runtime_progress_text(install: &InstallStatus) -> Option<String> {
    if !runtime_is_pulling(install) {
        return None;
    }
    let copied = format_bytes(install.bytes_pulled);
    let mut text = if install.total_bytes > 0 {
        format!("{copied} / {} copied", format_bytes(install.total_bytes))
    } else {
        format!("{copied} copied")
    };
    if install.bytes_per_second > 0 {
        text.push_str(&format!(" · {}", format_speed(install.bytes_per_second)));
    }
    if install.total_bytes > 0 && install.eta_seconds >= 0 {
        text.push_str(&format!(" · {} left", format_duration(install.eta_seconds)));
    }
    Some(text)
}

fn is_runtime_setup_status(status: &str) -> bool {
    status.contains("runtime image")
}

fn runtime_setup_title(install: &InstallStatus) -> String {
    let image_ref = runtime_download_image_ref(&install.profile_id);
    let phase = if install.cancel_requested && !install_is_terminal(install) {
        "Cancelling"
    } else {
        runtime_phase(&install.status)
    };
    format!("{phase} {}", runtime_name(image_ref))
}

fn runtime_detail_line(install: &InstallStatus) -> String {
    let image_ref = runtime_download_image_ref(&install.profile_id);
    if install.status.starts_with("Failed:") {
        format!("{} · {}", install.status, compact_image_ref(image_ref))
    } else {
        compact_image_ref(image_ref)
    }
}

fn runtime_download_image_ref(profile_id: &str) -> &str {
    profile_id.strip_prefix("runtime:").unwrap_or(profile_id)
}

fn runtime_download_runtime_id(profile_id: &str) -> Option<String> {
    let image_ref = profile_id.strip_prefix("runtime:")?;
    Some(runtime_name_and_variant(image_ref).0.to_string())
}

fn catalog_profile_runtime_ids() -> HashMap<String, String> {
    use aileron_varlink::aileron_Models::VarlinkClientInterface;

    aileron_ipc::client::connect_with_timeout(std::time::Duration::from_secs(3))
        .map_err(|e| e.to_string())
        .and_then(|conn| {
            let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
            client.list_catalog().call().map_err(|e| e.to_string())
        })
        .map(|reply| {
            reply
                .profiles
                .into_iter()
                .map(|profile| (profile.profile_id, profile.runtime_id))
                .collect()
        })
        .unwrap_or_default()
}

fn runtime_phase(status: &str) -> &'static str {
    if status.starts_with("Failed:") {
        "Failed to prepare"
    } else if status == "Completed" {
        "Prepared"
    } else if status.contains("Cancelling") {
        "Cancelling"
    } else if status.contains("Finalizing") || status.contains("finalizing") {
        "Finalizing"
    } else if status.contains("Unpacking") || status.contains("unpack") {
        "Unpacking"
    } else if status.contains("Pulling") || status.contains("Copying") {
        "Pulling"
    } else {
        "Preparing"
    }
}

fn runtime_name_and_variant(image_ref: &str) -> (&str, &str) {
    let (name, variant) = aileron_varlink::models::image_name_and_tag(image_ref);
    (
        name.strip_prefix("aileron-runtime-").unwrap_or(name),
        variant.unwrap_or("runtime"),
    )
}

fn runtime_name(image_ref: &str) -> String {
    let (name, variant) = runtime_name_and_variant(image_ref);
    format!("{} runtime ({variant})", name.replace('-', " "))
}

fn compact_image_ref(image_ref: &str) -> String {
    let Some((registry, rest)) = image_ref.split_once('/') else {
        return image_ref.to_string();
    };
    let Some((_, image)) = rest.rsplit_once('/') else {
        return image_ref.to_string();
    };
    format!("{registry}/…/{image}")
}

fn cancel_install(profile_id: &str, window: Option<gtk4::Window>) {
    use aileron_varlink::aileron_Models::VarlinkClientInterface;

    let result = aileron_ipc::client::connect()
        .map_err(|e| e.to_string())
        .and_then(|conn| {
            let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
            client
                .cancel_install(profile_id.to_string())
                .call()
                .map_err(|e| e.to_string())
        });

    if let Err(reason) = result {
        let dialog = AlertDialog::builder()
            .heading("Cancel failed")
            .body(&reason)
            .build();
        dialog.add_response("ok", "OK");
        dialog.set_default_response(Some("ok"));
        dialog.present(window.as_ref());
    }
}

fn confirm_cancel_install(profile_id: &str, window: Option<gtk4::Window>) {
    let dialog = AlertDialog::builder()
        .heading("Cancel download?")
        .body("The current download or runtime setup will stop. You can start it again later.")
        .build();
    dialog.add_response("keep", "Keep downloading");
    dialog.add_response("cancel", "Cancel download");
    dialog.set_response_appearance("cancel", libadwaita::ResponseAppearance::Destructive);
    dialog.set_close_response("keep");

    let profile_id = profile_id.to_string();
    let window_for_response = window.clone();
    dialog.connect_response(None, move |_, response| {
        if response == "cancel" {
            cancel_install(&profile_id, window_for_response.clone());
        }
    });
    dialog.present(window.as_ref());
}

fn clear_list(list: &ListBox) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn runtime_name_is_human_readable() {
        let pinned = "ghcr.io/example/aileron-runtime-whisper-cpp:cuda@sha256:abc";
        assert_eq!(runtime_name(pinned), "whisper cpp runtime (cuda)");
        assert_eq!(
            runtime_download_runtime_id(&format!("runtime:{pinned}")).as_deref(),
            Some("whisper-cpp")
        );
        assert_eq!(
            runtime_name("ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:rocm"),
            "llm vision whisper runtime (rocm)"
        );
    }

    #[test]
    fn compact_image_ref_keeps_registry_and_image() {
        assert_eq!(
            compact_image_ref("ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:rocm"),
            "ghcr.io/…/aileron-runtime-llm-vision-whisper:rocm"
        );
    }

    #[test]
    fn runtime_setup_text_hides_unknown_size_and_speed() {
        let install = InstallStatus {
            profile_id: "runtime:ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:rocm"
                .to_string(),
            bytes_pulled: 0,
            total_bytes: 0,
            bytes_per_second: 0,
            eta_seconds: -1,
            status: "Pulling runtime image...".to_string(),
            cancel_requested: false,
        };

        let title = runtime_setup_title(&install);
        let detail = runtime_detail_line(&install);

        assert_eq!(title, "Pulling llm vision whisper runtime (rocm)");
        assert_eq!(detail, "ghcr.io/…/aileron-runtime-llm-vision-whisper:rocm");
        assert!(!title.contains("size unknown"));
        assert!(!title.contains("speed calculating"));
        assert!(!detail.contains("size unknown"));
        assert!(!detail.contains("speed calculating"));
    }

    #[test]
    fn profile_subtitle_hides_model_progress_during_runtime_setup() {
        let runtime_install = InstallStatus {
            profile_id: "runtime:ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:vulkan"
                .to_string(),
            bytes_pulled: 0,
            total_bytes: 0,
            bytes_per_second: 0,
            eta_seconds: -1,
            status: "Preparing runtime image...".to_string(),
            cancel_requested: false,
        };
        let subtitle = download_subtitle(
            0,
            600_000_000,
            0,
            -1,
            "Preparing runtime image...",
            false,
            Some(&runtime_install),
        );

        assert_eq!(subtitle, "Preparing llm vision whisper runtime (vulkan)");
        assert!(!subtitle.contains("0.0 / 0.6 GB"));
        assert!(!subtitle.contains("speed calculating"));
    }

    #[test]
    fn profile_subtitle_shows_runtime_bytes() {
        let runtime_install = InstallStatus {
            profile_id: "runtime:ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:vulkan"
                .to_string(),
            bytes_pulled: 42,
            total_bytes: 100,
            bytes_per_second: 0,
            eta_seconds: -1,
            status: "Pulling runtime image...".to_string(),
            cancel_requested: false,
        };

        assert_eq!(
            runtime_profile_subtitle(&runtime_install),
            "Pulling llm vision whisper runtime (vulkan) · 42 B / 100 B copied"
        );
    }

    #[hegel::test]
    fn runtime_fraction_is_clamped_to_display_range(tc: TestCase) {
        let bytes_pulled = tc.draw(gs::integers::<i64>().min_value(-200).max_value(200));
        let runtime_install = InstallStatus {
            profile_id: "runtime:ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:vulkan"
                .to_string(),
            bytes_pulled,
            total_bytes: 100,
            bytes_per_second: 0,
            eta_seconds: -1,
            status: "Pulling runtime image...".to_string(),
            cancel_requested: false,
        };

        let expected = (bytes_pulled as f64 / 100.0).clamp(0.0, 1.0);

        assert_eq!(runtime_progress_fraction(&runtime_install), Some(expected));
    }

    #[test]
    fn runtime_bytes_use_adaptive_decimal_units() {
        for (bytes, expected) in [
            (-1, "0 B"),
            (0, "0 B"),
            (999, "999 B"),
            (1_000, "1.0 KB"),
            (1_500_000, "1.5 MB"),
            (2_000_000_000, "2.0 GB"),
        ] {
            assert_eq!(format_bytes(bytes), expected);
        }
    }

    #[test]
    fn runtime_copy_progress_handles_known_unknown_and_zero_sizes() {
        let mut install = install_status("runtime:stub:cpu", "Pulling runtime image...");
        assert_eq!(runtime_progress_fraction(&install), None);
        assert_eq!(
            runtime_progress_text(&install).as_deref(),
            Some("0 B copied")
        );

        install.bytes_pulled = 1_500_000;
        install.total_bytes = 3_000_000;
        install.bytes_per_second = 1_000;
        install.eta_seconds = 1_500;
        assert_eq!(runtime_progress_fraction(&install), Some(0.5));
        assert_eq!(
            runtime_progress_text(&install).as_deref(),
            Some("1.5 MB / 3.0 MB copied · 1.0 KB/s · 25m 0s left")
        );

        install.total_bytes = 0;
        install.status = "Copying runtime image blobs...".to_string();
        assert_eq!(runtime_phase(&install.status), "Pulling");
        assert_eq!(runtime_progress_fraction(&install), None);
        assert_eq!(
            runtime_progress_text(&install).as_deref(),
            Some("1.5 MB copied · 1.0 KB/s")
        );

        install.bytes_pulled = 0;
        install.total_bytes = 100;
        install.bytes_per_second = 0;
        install.eta_seconds = -1;
        assert_eq!(runtime_progress_fraction(&install), Some(0.0));
        assert_eq!(
            runtime_progress_text(&install).as_deref(),
            Some("0 B / 100 B copied")
        );
    }

    #[test]
    fn runtime_copy_wording_preserves_progress() {
        for status in [
            "Copying runtime image blobs...",
            "Copying runtime image layers",
            "Copying blobs",
        ] {
            let mut install = install_status("runtime:stub:cpu", status);
            install.bytes_pulled = 1000;
            install.total_bytes = 2000;
            assert_eq!(runtime_phase(status), "Pulling");
            assert_eq!(runtime_progress_fraction(&install), Some(0.5));
            assert_eq!(
                runtime_progress_text(&install).as_deref(),
                Some("1.0 KB / 2.0 KB copied")
            );
        }
    }

    #[test]
    fn runtime_non_copy_phases_hide_stale_progress() {
        for (status, phase, terminal) in [
            ("Preparing runtime image...", "Preparing", false),
            ("Finalizing runtime image...", "Finalizing", false),
            ("Unpacking runtime image...", "Unpacking", false),
            ("Cancelling runtime setup...", "Cancelling", false),
            ("Failed: cancelled", "Failed to prepare", true),
            ("Failed: Pulling image failed", "Failed to prepare", true),
            ("Failed: Copying image failed", "Failed to prepare", true),
            ("Completed", "Prepared", true),
        ] {
            let mut install = install_status("runtime:stub:cpu", status);
            install.bytes_pulled = 100;
            install.total_bytes = 100;
            install.bytes_per_second = 10;
            install.eta_seconds = 0;
            assert_eq!(runtime_progress_fraction(&install), None, "{status}");
            assert_eq!(runtime_progress_text(&install), None, "{status}");
            assert_eq!(install_is_terminal(&install), terminal, "{status}");
            assert_eq!(
                runtime_profile_subtitle(&install),
                format!("{phase} stub runtime (cpu)")
            );
            if status.starts_with("Failed:") {
                assert!(runtime_detail_line(&install).contains(status));
            }
        }

        let mut install = install_status("runtime:stub:cpu", "Pulling runtime image...");
        install.total_bytes = 100;
        install.cancel_requested = true;
        assert_eq!(runtime_progress_fraction(&install), None);
        assert_eq!(runtime_progress_text(&install), None);
        assert_eq!(
            runtime_setup_title(&install),
            "Cancelling stub runtime (cpu)"
        );
        install.status = "Failed: cancelled".to_string();
        assert_eq!(
            runtime_setup_title(&install),
            "Failed to prepare stub runtime (cpu)"
        );
        assert!(install_is_terminal(&install));
    }

    #[test]
    fn derives_runtime_id_from_runtime_download_ref() {
        assert_eq!(
            runtime_download_runtime_id(
                "runtime:ghcr.io/razzeee/aileron-runtime-llm-vision-whisper:rocm"
            )
            .as_deref(),
            Some("llm-vision-whisper")
        );
    }

    #[hegel::test]
    fn runtime_download_runtime_id_strips_runtime_prefix_and_tag(tc: TestCase) {
        let runtime_id = tc.draw(gs::sampled_from(vec![
            "llm-vision-whisper".to_string(),
            "stub".to_string(),
        ]));
        let variant = tc.draw(gs::sampled_from(vec![
            "cpu".to_string(),
            "cuda".to_string(),
            "rocm".to_string(),
            "vulkan".to_string(),
        ]));
        let profile_id = format!("runtime:ghcr.io/example/aileron-runtime-{runtime_id}:{variant}");

        assert_eq!(
            runtime_download_runtime_id(&profile_id).as_deref(),
            Some(runtime_id.as_str())
        );
    }

    #[test]
    fn matches_runtime_downloads_to_profile_runtime_ids() {
        let profile_a = install_status("profile-a", "Preparing runtime image...");
        let profile_b = install_status("profile-b", "Preparing runtime image...");
        let downloading_profile = install_status("profile-a", "Downloading model.gguf...");
        let runtime_a = install_status(
            "runtime:ghcr.io/example/aileron-runtime-runtime-a:cpu",
            "Pulling runtime image...",
        );
        let runtime_b = install_status(
            "runtime:ghcr.io/example/aileron-runtime-runtime-b:cpu",
            "Pulling runtime image...",
        );
        let profile_runtime_ids = HashMap::from([
            ("profile-a".to_string(), "runtime-a".to_string()),
            ("profile-b".to_string(), "runtime-b".to_string()),
        ]);

        assert_eq!(
            matching_runtime_installs(
                &profile_a,
                &[runtime_a.clone(), runtime_b.clone()],
                &profile_runtime_ids,
            )
            .iter()
            .map(|install| install.profile_id.as_str())
            .collect::<Vec<_>>(),
            vec![runtime_a.profile_id.as_str()]
        );
        assert_eq!(
            matching_runtime_installs(
                &profile_b,
                &[runtime_a, runtime_b.clone()],
                &profile_runtime_ids
            )
            .iter()
            .map(|install| install.profile_id.as_str())
            .collect::<Vec<_>>(),
            vec![runtime_b.profile_id.as_str()]
        );
        assert!(
            matching_runtime_installs(
                &downloading_profile,
                std::slice::from_ref(&runtime_b),
                &profile_runtime_ids,
            )
            .is_empty()
        );
    }

    fn install_status(profile_id: &str, status: &str) -> InstallStatus {
        InstallStatus {
            profile_id: profile_id.to_string(),
            bytes_pulled: 0,
            total_bytes: 0,
            bytes_per_second: 0,
            eta_seconds: -1,
            status: status.to_string(),
            cancel_requested: false,
        }
    }
}
