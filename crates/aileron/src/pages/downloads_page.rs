use std::collections::{HashMap, HashSet};
use std::{cell::RefCell, rc::Rc};

use aileron_varlink::aileron_Models::InstallStatus;
use gtk4::pango;
use gtk4::prelude::*;
use gtk4::{Box, Button, Label, ListBox, Orientation, ProgressBar, Spinner};
use libadwaita::prelude::*;
use libadwaita::{AlertDialog, ApplicationWindow, Breakpoint};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};

use super::{
    LiveList, RefreshGeneration, format_duration, format_speed, install_is_terminal_status,
};

pub struct DownloadsPage {
    pending_installs: Vec<Option<String>>,
    dialog: libadwaita::Dialog,
    window: glib::WeakRef<ApplicationWindow>,
}

#[derive(Debug)]
pub enum DownloadsMsg {
    Refresh,
    Open,
    InstallStarted(Option<String>),
    InstallFinished(Option<String>),
}

pub struct DownloadsWidgets {
    rows: LiveList<DownloadRow>,
    pages: gtk4::Stack,
    last_active: Rc<RefCell<Vec<InstallStatus>>>,
    refresh: RefreshGeneration,
    indicator: DownloadIndicator,
}

#[derive(Clone)]
struct DownloadIndicator {
    button: Button,
    icon: gtk4::Image,
    spinner: Spinner,
    name: Label,
    percentage: Label,
    progress: ProgressBar,
    status: Label,
}

impl SimpleComponent for DownloadsPage {
    type Init = (ApplicationWindow, Breakpoint);
    type Input = DownloadsMsg;
    type Output = ();
    type Widgets = DownloadsWidgets;
    type Root = Button;

    fn init_root() -> Self::Root {
        Button::builder()
            .css_classes(["flat"])
            .margin_start(4)
            .margin_end(4)
            .margin_bottom(4)
            .visible(false)
            .build()
    }

    fn init(
        (window, breakpoint): Self::Init,
        button: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let list_box = build_list();
        let empty = libadwaita::StatusPage::builder()
            .icon_name("folder-download-symbolic")
            .title("No Active Downloads")
            .description("Model and runtime downloads appear here.")
            .css_classes(["compact"])
            .build();
        let scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(320)
            .child(&list_box)
            .build();
        let pages = gtk4::Stack::new();
        pages.set_vhomogeneous(false);
        pages.add_named(&empty, Some("empty"));
        pages.add_named(&scroll, Some("transfers"));
        let toolbar = libadwaita::ToolbarView::new();
        toolbar.set_width_request(460);
        breakpoint.add_setter(&toolbar, "width-request", Some(&300_i32.to_value()));
        toolbar.add_top_bar(&libadwaita::HeaderBar::new());
        toolbar.set_content(Some(&pages));
        let dialog = libadwaita::Dialog::builder()
            .title("Downloads")
            .follows_content_size(true)
            .child(&toolbar)
            .build();
        let open = sender.clone();
        button.connect_clicked(move |_| open.input(DownloadsMsg::Open));
        let layout = Box::new(Orientation::Vertical, 4);
        let line = Box::new(Orientation::Horizontal, 6);
        let icon = gtk4::Image::from_icon_name("folder-download-symbolic");
        let spinner = Spinner::new();
        line.append(&icon);
        line.append(&spinner);
        let status = Label::new(Some("Downloading"));
        status.add_css_class("body");
        status.set_xalign(0.0);
        status.set_hexpand(true);
        line.append(&status);
        let percentage = Label::new(None);
        percentage.add_css_class("caption");
        percentage.add_css_class("dim-label");
        line.append(&percentage);
        layout.append(&line);
        let name = Label::new(None);
        configure_download_label(&name, 20);
        name.add_css_class("dim-label");
        name.add_css_class("caption");
        let detail = Box::new(Orientation::Vertical, 4);
        detail.append(&name);
        let progress = ProgressBar::new();
        detail.append(&progress);
        layout.append(&detail);
        button.set_child(Some(&layout));
        breakpoint.add_setter(&status, "visible", Some(&false.to_value()));
        breakpoint.add_setter(&detail, "visible", Some(&false.to_value()));
        breakpoint.add_setter(
            &line,
            "orientation",
            Some(&Orientation::Vertical.to_value()),
        );
        window.connect_map(move |_| sender.input(DownloadsMsg::Refresh));
        let model = DownloadsPage {
            pending_installs: Vec::new(),
            dialog,
            window: window.downgrade(),
        };
        let widgets = DownloadsWidgets {
            rows: LiveList::new(&list_box),
            pages,
            last_active: Rc::default(),
            refresh: RefreshGeneration::default(),
            indicator: DownloadIndicator {
                button,
                icon,
                spinner,
                name,
                percentage,
                progress,
                status,
            },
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
            DownloadsMsg::Open => {
                if let Some(window) = self.window.upgrade() {
                    self.dialog.present(Some(&window));
                }
            }
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _: ComponentSender<Self>) {
        let refresh = widgets.refresh.clone();
        let generation = refresh.begin();
        let window = self.window.clone();
        let rows = widgets.rows.clone();
        let pages = widgets.pages.clone();
        let pending = self.pending_installs.clone();
        let indicator = widgets.indicator.clone();
        let last_active = widgets.last_active.clone();
        glib::spawn_future_local(async move {
            let mut runtime_ids = HashMap::new();
            while window.upgrade().is_some_and(|w| w.is_mapped()) && refresh.is_current(generation)
            {
                let result = gio::spawn_blocking(move || {
                    let installs = load_active_installs();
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
                if !refresh.is_current(generation) {
                    return;
                }
                let (installs, ids) = result.unwrap_or_else(|_| {
                    (Err("Download status task failed.".into()), HashMap::new())
                });
                runtime_ids = ids;
                let error = match installs {
                    Ok(active) => {
                        last_active.replace(active);
                        None
                    }
                    Err(reason) => Some(reason),
                };
                let busy = {
                    let active = last_active.borrow();
                    render_downloads(&rows, &active, error.as_deref(), &runtime_ids, &pending);
                    pages.set_visible_child_name(if rows.is_empty() {
                        "empty"
                    } else {
                        "transfers"
                    });
                    indicator.update(&active, &pending, error.is_some())
                };
                glib::timeout_future_seconds(if busy { 2 } else { 8 }).await;
            }
        });
    }
}

impl DownloadIndicator {
    fn update(&self, active: &[InstallStatus], pending: &[Option<String>], stale: bool) -> bool {
        let busy = !active.is_empty() || !pending.is_empty();
        self.button.set_visible(busy);
        let label = match active {
            [] if !busy => String::new(),
            [one] => download_title(&one.profile_id),
            [] => pending
                .iter()
                .flatten()
                .next()
                .cloned()
                .unwrap_or_else(|| "Profile installation".into()),
            many => format!("{} active transfers", many.len()),
        };
        let text = if !busy {
            "Downloads"
        } else if stale {
            "Download status unavailable"
        } else if active.is_empty() {
            "Preparing download"
        } else {
            "Downloading"
        };
        self.status.set_label(text);
        self.name.set_label(&label);
        let fraction = if stale { None } else { total_progress(active) };
        let indeterminate = busy && fraction.is_none();
        self.icon.set_visible(!indeterminate);
        self.spinner.set_visible(indeterminate);
        self.spinner.set_spinning(indeterminate);
        let percent = fraction
            .map(|f| format!("{:.0}%", f * 100.0))
            .unwrap_or_default();
        self.percentage.set_text(&percent);
        self.percentage.set_visible(fraction.is_some());
        self.progress.set_visible(fraction.is_some());
        if let Some(f) = fraction {
            self.progress.set_fraction(f);
        }
        let description = if !label.is_empty() {
            format!("{text}: {label} {percent}")
        } else {
            text.into()
        };
        self.button.set_tooltip_text(Some(description.trim_end()));
        self.button
            .update_property(&[gtk4::accessible::Property::Label(description.trim_end())]);
        busy
    }
}

fn total_progress(active: &[InstallStatus]) -> Option<f64> {
    let mut copied = 0.0;
    let mut total = 0.0;
    for i in active {
        let (pulled, size) = measurable_bytes(i)?;
        copied += pulled;
        total += size;
    }
    (total > 0.0).then(|| copied / total)
}

fn build_list() -> ListBox {
    ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .valign(gtk4::Align::Start)
        .margin_top(12)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build()
}

pub(super) fn load_active_installs() -> Result<Vec<InstallStatus>, String> {
    use aileron_varlink::aileron_Models::VarlinkClientInterface;
    aileron_ipc::client::connect_with_timeout(std::time::Duration::from_secs(3))
        .map_err(|e| e.to_string())
        .and_then(|conn| {
            let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
            client
                .list_installs()
                .call()
                .map(|mut reply| {
                    reply.installs.retain(|i| !install_is_terminal(i));
                    reply
                        .installs
                        .sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
                    reply.installs
                })
                .map_err(|e| e.to_string())
        })
}

fn render_downloads(
    list: &LiveList<DownloadRow>,
    installs: &[InstallStatus],
    error: Option<&str>,
    profile_runtime_ids: &HashMap<String, String>,
    pending: &[Option<String>],
) {
    let mut items = Vec::new();
    if let Some(reason) = error {
        items.push((
            "error".into(),
            DownloadItem::message("Downloads unavailable", reason),
        ));
    }
    for profile in pending
        .iter()
        .flatten()
        .collect::<std::collections::BTreeSet<_>>()
    {
        if installs.iter().any(|row| row.profile_id == *profile) {
            continue;
        }
        items.push((
            format!("pending:{profile}"),
            DownloadItem::message("Preparing profile installation…", profile),
        ));
    }
    if installs.is_empty() && pending.contains(&None) {
        items.push((
            "pending:url".into(),
            DownloadItem::message("Preparing download", "Installing a profile from URL."),
        ));
    }
    let (profile_installs, runtime_installs): (Vec<_>, Vec<_>) = installs
        .iter()
        .partition(|install| !is_runtime_download(&install.profile_id));

    let mut grouped_runtime_downloads = HashSet::new();

    for install in &profile_installs {
        items.push((
            format!("profile:{}", install.profile_id),
            DownloadItem::profile(install),
        ));
        for runtime_install in
            matching_runtime_installs(install, &runtime_installs, profile_runtime_ids)
        {
            grouped_runtime_downloads.insert(runtime_install.profile_id.clone());
            items.push((
                format!(
                    "group:{}:{}",
                    install.profile_id, runtime_install.profile_id
                ),
                DownloadItem::runtime(runtime_install, true),
            ));
        }
    }
    for install in &runtime_installs {
        if !grouped_runtime_downloads.contains(&install.profile_id) {
            items.push((
                install.profile_id.clone(),
                DownloadItem::runtime(install, false),
            ));
        }
    }
    list.refresh(items, DownloadRow::create, DownloadRow::update);
}

#[derive(Default)]
struct DownloadItem {
    title: String,
    subtitle: String,
    progress_text: Option<String>,
    fraction: Option<f64>,
    spinning: bool,
    grouped: bool,
    cancel_id: Option<String>,
    cancelling: bool,
}

impl DownloadItem {
    fn message(title: &str, subtitle: &str) -> Self {
        Self {
            title: title.into(),
            subtitle: subtitle.into(),
            ..Self::default()
        }
    }

    fn profile(install: &InstallStatus) -> Self {
        let fraction = progress_fraction(install);
        Self {
            title: download_title(&install.profile_id),
            subtitle: download_subtitle(
                install.bytes_pulled,
                install.total_bytes,
                install.bytes_per_second,
                install.eta_seconds,
                &install.status,
                install.cancel_requested,
                None,
            ),
            fraction,
            spinning: fraction.is_none(),
            cancel_id: Some(install.profile_id.clone()),
            cancelling: install.cancel_requested,
            ..Self::default()
        }
    }

    fn runtime(install: &InstallStatus, grouped: bool) -> Self {
        let fraction = progress_fraction(install);
        Self {
            title: runtime_setup_title(install),
            subtitle: runtime_detail_line(install),
            progress_text: runtime_progress_text(install),
            fraction,
            spinning: fraction.is_none(),
            cancel_id: Some(install.profile_id.clone()),
            cancelling: install.cancel_requested,
            grouped,
        }
    }
}

#[derive(Clone)]
struct DownloadRow {
    title: Label,
    percentage: Label,
    subtitle: Label,
    progress_text: Label,
    progress: ProgressBar,
    spinner: Spinner,
    cancel: Button,
}

impl DownloadRow {
    fn create(item: &DownloadItem) -> (gtk4::ListBoxRow, Self) {
        let content = Box::new(Orientation::Horizontal, 12);
        content.set_margin_top(if item.grouped { 6 } else { 10 });
        content.set_margin_bottom(10);
        content.set_margin_start(if item.grouped { 32 } else { 16 });
        content.set_margin_end(12);
        let details = Box::new(Orientation::Vertical, 6);
        details.set_hexpand(true);
        let title = Label::new(None);
        configure_download_label(&title, 48);
        let heading = Box::new(Orientation::Horizontal, 8);
        heading.append(&title);
        let percentage = Label::new(None);
        percentage.add_css_class("numeric");
        percentage.add_css_class("dim-label");
        heading.append(&percentage);
        details.append(&heading);
        let progress = ProgressBar::new();
        details.append(&progress);
        let subtitle = Label::new(None);
        let progress_text = Label::new(None);
        for label in [&subtitle, &progress_text] {
            configure_download_label(label, 64);
            label.add_css_class("dim-label");
            label.add_css_class("caption");
            label.set_ellipsize(pango::EllipsizeMode::None);
            label.set_wrap(true);
            label.set_wrap_mode(pango::WrapMode::WordChar);
            details.append(label);
        }
        content.append(&details);
        let spinner = Spinner::new();
        spinner.set_valign(gtk4::Align::Center);
        content.append(&spinner);
        let cancel = Button::from_icon_name("process-stop-symbolic");
        cancel.add_css_class("circular");
        cancel.set_tooltip_text(Some("Cancel Download"));
        cancel.set_valign(gtk4::Align::Center);
        if let Some(id) = item.cancel_id.clone() {
            cancel
                .connect_clicked(move |btn| confirm_cancel_install(&id, btn.root().and_downcast()));
        }
        content.append(&cancel);
        let row = gtk4::ListBoxRow::builder()
            .activatable(false)
            .child(&content)
            .build();
        (
            row,
            Self {
                title,
                percentage,
                subtitle,
                progress_text,
                progress,
                spinner,
                cancel,
            },
        )
    }

    fn update(&self, item: &DownloadItem) {
        self.title.set_label(&item.title);
        self.title.set_tooltip_text(Some(&item.title));
        self.subtitle.set_label(&item.subtitle);
        self.progress_text
            .set_label(item.progress_text.as_deref().unwrap_or_default());
        self.progress_text.set_visible(item.progress_text.is_some());
        if let Some(fraction) = item.fraction {
            self.progress.set_fraction(fraction);
            self.percentage
                .set_label(&format!("{:.0}%", fraction * 100.0));
        }
        self.percentage.set_visible(item.fraction.is_some());
        self.progress.set_visible(item.fraction.is_some());
        self.spinner.set_spinning(item.spinning);
        self.spinner.set_visible(item.spinning);
        self.cancel.set_visible(item.cancel_id.is_some());
        self.cancel.set_sensitive(!item.cancelling);
    }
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
    runtime_installs: &[&'a InstallStatus],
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
        .copied()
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
        String::new()
    };
    let eta = if eta_seconds >= 0 {
        format!(" · {} left", format_duration(eta_seconds))
    } else {
        String::new()
    };
    if total_bytes > 0 {
        format!(
            "{} · {} / {}{}{}",
            prefix,
            format_bytes(bytes_pulled),
            format_bytes(total_bytes),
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

fn measurable_bytes(install: &InstallStatus) -> Option<(f64, f64)> {
    let copying = if is_runtime_download(&install.profile_id) {
        runtime_is_pulling(install)
    } else {
        !is_runtime_setup_status(&install.status)
    };
    (copying && install.total_bytes > 0).then(|| {
        (
            install.bytes_pulled.clamp(0, install.total_bytes) as f64,
            install.total_bytes as f64,
        )
    })
}

fn progress_fraction(install: &InstallStatus) -> Option<f64> {
    measurable_bytes(install).map(|(copied, total)| copied / total)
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

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn sidebar_progress_weights_known_transfers_by_size() {
        let mut model = install_status("model", "Downloading");
        model.bytes_pulled = 50;
        model.total_bytes = 100;
        let mut runtime = install_status("runtime:stub:cpu", "Pulling runtime image...");
        runtime.total_bytes = 400;
        assert_eq!(total_progress(&[model.clone(), runtime.clone()]), Some(0.1));
        runtime.total_bytes = 0;
        assert_eq!(total_progress(&[model, runtime]), None);
        assert_eq!(total_progress(&[]), None);
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn progress_refresh_keeps_download_row() {
        gtk4::init().unwrap();
        let list = ListBox::new();
        let window = gtk4::Window::builder().child(&list).build();
        window.present();
        let rows = LiveList::new(&list);
        let mut install = install_status("test-profile", "Downloading model");
        install.total_bytes = 100;
        render_downloads(
            &rows,
            std::slice::from_ref(&install),
            None,
            &HashMap::new(),
            &[],
        );
        let row = list.row_at_index(0).unwrap();
        let cancel = rows.rows.borrow()["profile:test-profile"].1.cancel.clone();
        assert!(cancel.grab_focus());
        render_downloads(
            &rows,
            std::slice::from_ref(&install),
            Some("Connection lost"),
            &HashMap::new(),
            &[],
        );
        assert_eq!(list.row_at_index(1).unwrap(), row);
        assert!(cancel.is_visible());
        install.bytes_pulled = 64;
        render_downloads(&rows, &[install], None, &HashMap::new(), &[]);
        assert_eq!(list.row_at_index(0).unwrap(), row);
        assert_eq!(
            gtk4::prelude::GtkWindowExt::focus(&window),
            Some(cancel.upcast())
        );
        assert_eq!(
            rows.rows.borrow()["profile:test-profile"]
                .1
                .progress
                .fraction(),
            0.64
        );
        window.close();
    }

    #[test]
    fn runtime_row_cancels_the_runtime_transfer() {
        let mut runtime = install_status("runtime:stub:cpu", "Pulling runtime image...");
        runtime.cancel_requested = true;
        let item = DownloadItem::runtime(&runtime, false);
        assert_eq!(item.cancel_id.as_deref(), Some("runtime:stub:cpu"));
        assert!(item.cancelling);
    }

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

        assert_eq!(progress_fraction(&runtime_install), Some(expected));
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
        assert_eq!(progress_fraction(&install), None);
        assert_eq!(
            runtime_progress_text(&install).as_deref(),
            Some("0 B copied")
        );

        install.bytes_pulled = 1_500_000;
        install.total_bytes = 3_000_000;
        install.bytes_per_second = 1_000;
        install.eta_seconds = 1_500;
        assert_eq!(progress_fraction(&install), Some(0.5));
        assert_eq!(
            runtime_progress_text(&install).as_deref(),
            Some("1.5 MB / 3.0 MB copied · 1.0 KB/s · 25m 0s left")
        );

        install.total_bytes = 0;
        install.status = "Copying runtime image blobs...".to_string();
        assert_eq!(runtime_phase(&install.status), "Pulling");
        assert_eq!(progress_fraction(&install), None);
        assert_eq!(
            runtime_progress_text(&install).as_deref(),
            Some("1.5 MB copied · 1.0 KB/s")
        );

        install.bytes_pulled = 0;
        install.total_bytes = 100;
        install.bytes_per_second = 0;
        install.eta_seconds = -1;
        assert_eq!(progress_fraction(&install), Some(0.0));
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
            assert_eq!(progress_fraction(&install), Some(0.5));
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
            assert_eq!(progress_fraction(&install), None, "{status}");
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
        assert_eq!(progress_fraction(&install), None);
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
            matching_runtime_installs(&profile_a, &[&runtime_a, &runtime_b], &profile_runtime_ids,)
                .iter()
                .map(|install| install.profile_id.as_str())
                .collect::<Vec<_>>(),
            vec![runtime_a.profile_id.as_str()]
        );
        assert_eq!(
            matching_runtime_installs(&profile_b, &[&runtime_a, &runtime_b], &profile_runtime_ids)
                .iter()
                .map(|install| install.profile_id.as_str())
                .collect::<Vec<_>>(),
            vec![runtime_b.profile_id.as_str()]
        );
        assert!(
            matching_runtime_installs(&downloading_profile, &[&runtime_b], &profile_runtime_ids,)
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
