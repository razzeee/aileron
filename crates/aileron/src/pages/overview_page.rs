use aileron_varlink::{SUPPORTED_USE_CASES as USE_CASES, aileron_Models::InstallStatus};
use gtk4::prelude::*;
use gtk4::{Box, Button, Label, ListBox, Orientation, ScrolledWindow};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, PreferencesGroup, PreferencesPage};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};

use super::install_is_terminal_status;

#[derive(Default)]
pub struct OverviewPage {
    summary: Option<OverviewSummary>,
    refresh: SummaryRefresh,
}

#[derive(Default)]
enum SummaryRefresh {
    #[default]
    Idle,
    Loading,
    Queued,
}

impl SummaryRefresh {
    fn request(&mut self) -> bool {
        if matches!(self, Self::Idle) {
            *self = Self::Loading;
            true
        } else {
            *self = Self::Queued;
            false
        }
    }

    fn finish(&mut self) -> bool {
        matches!(std::mem::take(self), Self::Queued)
    }
}

#[derive(Debug)]
pub enum OverviewMsg {
    Refresh,
    Loaded(OverviewSummary),
}

pub struct OverviewWidgets {
    readiness_value: Label,
    downloads_value: Label,
    runtimes_value: Label,
    sessions_value: Label,
    details: ListBox,
}

#[derive(Clone, Debug, Default)]
pub struct OverviewSummary {
    ready_tasks: usize,
    active_downloads: usize,
    runtime_images: Option<i64>,
    active_sessions: usize,
    permissions: usize,
    errors: Vec<String>,
}

impl SimpleComponent for OverviewPage {
    type Init = ();
    type Input = OverviewMsg;
    type Output = ();
    type Widgets = OverviewWidgets;
    type Root = PreferencesPage;

    fn init_root() -> Self::Root {
        PreferencesPage::new()
    }

    fn init(
        (): Self::Init,
        page: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let widgets = build_page(&page, sender.clone());
        sender.input(OverviewMsg::Refresh);
        ComponentParts {
            model: OverviewPage::default(),
            widgets,
        }
    }

    fn update(&mut self, msg: Self::Input, sender: ComponentSender<Self>) {
        match msg {
            OverviewMsg::Refresh => {
                if !self.refresh.request() {
                    return;
                }
                glib::spawn_future_local(async move {
                    let summary = gio::spawn_blocking(load_summary).await.unwrap_or_else(|_| {
                        OverviewSummary {
                            errors: vec!["Could not load the overview.".into()],
                            ..Default::default()
                        }
                    });
                    sender.input(OverviewMsg::Loaded(summary));
                });
            }
            OverviewMsg::Loaded(summary) => {
                self.summary = Some(summary);
                if self.refresh.finish() {
                    sender.input(OverviewMsg::Refresh);
                }
            }
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _sender: ComponentSender<Self>) {
        clear_list(&widgets.details);
        let Some(summary) = &self.summary else {
            append_detail(
                &widgets.details,
                "Checking daemon status",
                "You can copy diagnostics while the overview loads.",
            );
            return;
        };
        widgets
            .readiness_value
            .set_text(&format!("{} / {}", summary.ready_tasks, USE_CASES.len()));
        widgets
            .downloads_value
            .set_text(&summary.active_downloads.to_string());
        widgets.runtimes_value.set_text(
            &summary
                .runtime_images
                .map_or_else(|| "Unknown".into(), |count| count.to_string()),
        );
        widgets
            .sessions_value
            .set_text(&summary.active_sessions.to_string());

        if summary.errors.is_empty() {
            append_detail(
                &widgets.details,
                "System reachable",
                "Daemon queries completed. Use the pages in the sidebar for detailed actions.",
            );
            append_detail(
                &widgets.details,
                "Permissions recorded",
                &format!("{} app capability decisions", summary.permissions),
            );
        } else {
            for error in &summary.errors {
                append_detail(&widgets.details, "Needs attention", error);
            }
        }
    }
}

fn build_page(page: &PreferencesPage, sender: ComponentSender<OverviewPage>) -> OverviewWidgets {
    let group = PreferencesGroup::new();
    group.set_title("Operations overview");
    group.set_description(Some(
        "A status-first snapshot of model readiness, downloads, runtimes, permissions, and sessions.",
    ));

    let refresh = Button::with_label("Refresh");
    refresh.set_valign(gtk4::Align::Center);
    refresh.connect_clicked(move |_| sender.input(OverviewMsg::Refresh));
    group.set_header_suffix(Some(&refresh));

    let grid = Box::new(Orientation::Vertical, 12);
    grid.set_margin_top(12);
    grid.set_margin_bottom(12);
    grid.set_margin_start(12);
    grid.set_margin_end(12);

    let metrics = Box::new(Orientation::Horizontal, 12);
    metrics.set_homogeneous(true);
    let (readiness_card, readiness_value) =
        metric_card("Task readiness", &format!("0 / {}", USE_CASES.len()));
    let (downloads_card, downloads_value) = metric_card("Downloads", "0");
    let (runtimes_card, runtimes_value) = metric_card("Runtime images", "0");
    let (sessions_card, sessions_value) = metric_card("Active sessions", "0");
    metrics.append(&readiness_card);
    metrics.append(&downloads_card);
    metrics.append(&runtimes_card);
    metrics.append(&sessions_card);
    grid.append(&metrics);

    let details = ListBox::new();
    details.set_selection_mode(gtk4::SelectionMode::None);
    details.add_css_class("boxed-list");
    let scroll = ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .min_content_height(220)
        .child(&details)
        .build();
    grid.append(&scroll);
    group.add(&grid);
    page.add(&group);

    let diagnostics = PreferencesGroup::new();
    let row = ActionRow::builder()
        .title("Local diagnostics")
        .subtitle("Check the portal, daemon and task availability. No model is run or downloaded.")
        .build();
    let copy = Button::with_label("Copy diagnostics");
    copy.set_valign(gtk4::Align::Center);
    row.add_suffix(&copy);
    diagnostics.add(&row);
    page.add(&diagnostics);
    let weak_row = row.downgrade();
    copy.connect_clicked(move |button| {
        let Some(row) = weak_row.upgrade() else {
            return;
        };
        button.set_sensitive(false);
        row.set_subtitle("Checking local setup…");
        let button = button.clone();
        glib::spawn_future_local(async move {
            match gio::spawn_blocking(aileronctl::doctor).await {
                Ok(report) => {
                    button.clipboard().set_text(&report.text);
                    row.set_subtitle("Diagnostics copied to the clipboard.");
                }
                Err(_) => row.set_subtitle("Could not collect diagnostics. Try again."),
            }
            button.set_sensitive(true);
        });
    });

    OverviewWidgets {
        readiness_value,
        downloads_value,
        runtimes_value,
        sessions_value,
        details,
    }
}

fn metric_card(title: &str, value: &str) -> (Box, Label) {
    let card = Box::new(Orientation::Vertical, 4);
    card.add_css_class("card");
    card.set_height_request(96);
    card.set_margin_top(4);
    card.set_margin_bottom(4);
    card.set_margin_start(4);
    card.set_margin_end(4);

    let content = Box::new(Orientation::Vertical, 6);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(14);
    content.set_margin_end(14);

    let title_label = Label::new(Some(title));
    title_label.set_xalign(0.0);
    title_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    title_label.add_css_class("dim-label");

    let value_label = Label::new(Some(value));
    value_label.set_xalign(0.0);
    value_label.add_css_class("title-1");

    content.append(&title_label);
    content.append(&value_label);
    card.append(&content);
    (card, value_label)
}

fn load_summary() -> OverviewSummary {
    let mut summary = OverviewSummary::default();
    let connect = || aileron_ipc::client::connect_with_timeout(std::time::Duration::from_secs(3));

    use aileron_varlink::aileron_Models::VarlinkClientInterface as ModelsClient;
    match connect() {
        Ok(conn) => {
            let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
            match client.list().call() {
                Ok(reply) => {
                    summary.ready_tasks = ready_task_count(&reply.profiles);
                }
                Err(e) => summary.errors.push(format!("Profiles unavailable: {e}")),
            }
            match client.list_installs().call() {
                Ok(reply) => {
                    summary.active_downloads = reply
                        .installs
                        .iter()
                        .filter(|install| !install_is_terminal(install))
                        .count();
                }
                Err(e) => summary.errors.push(format!("Downloads unavailable: {e}")),
            }
            match client.count_installed_runtime_images().call() {
                Ok(reply) => summary.runtime_images = Some(reply.count),
                Err(e) => summary
                    .errors
                    .push(format!("Runtime images unavailable: {e}")),
            }
        }
        Err(e) => {
            summary.errors.push(format!("Daemon not reachable: {e}"));
            return summary;
        }
    }

    use aileron_varlink::aileron_Sessions::VarlinkClientInterface as SessionsClient;
    match connect() {
        Ok(conn) => {
            let mut client = aileron_varlink::aileron_Sessions::VarlinkClient::new(conn);
            match client.list_active().call() {
                Ok(reply) => summary.active_sessions = reply.sessions.len(),
                Err(e) => summary.errors.push(format!("Sessions unavailable: {e}")),
            }
        }
        Err(e) => summary
            .errors
            .push(format!("Session service unavailable: {e}")),
    }

    use aileron_varlink::aileron_Permissions::VarlinkClientInterface as PermissionsClient;
    match connect() {
        Ok(conn) => {
            let mut client = aileron_varlink::aileron_Permissions::VarlinkClient::new(conn);
            match client.list_app_permissions().call() {
                Ok(reply) => summary.permissions = reply.permissions.len(),
                Err(e) => summary.errors.push(format!("Permissions unavailable: {e}")),
            }
        }
        Err(e) => summary
            .errors
            .push(format!("Permission service unavailable: {e}")),
    }

    summary
}

fn install_is_terminal(install: &InstallStatus) -> bool {
    install_is_terminal_status(&install.status)
}

fn ready_task_count(profiles: &[aileron_varlink::aileron_Models::ProfileInfo]) -> usize {
    USE_CASES
        .iter()
        .filter(|use_case| {
            profiles.iter().any(|profile| {
                profile
                    .use_cases
                    .iter()
                    .any(|supported| supported == **use_case)
                    && profile
                        .assigned_use_cases
                        .iter()
                        .any(|assigned| assigned == **use_case)
            })
        })
        .count()
}

fn append_detail(list: &ListBox, title: &str, subtitle: &str) {
    let row = ActionRow::new();
    row.set_title(title);
    row.set_subtitle(subtitle);
    list.append(&row);
}

fn clear_list(list: &ListBox) {
    while let Some(child) = list.first_child() {
        list.remove(&child);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aileron_varlink::aileron_Models::ProfileInfo;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn requests_during_a_summary_load_trigger_one_follow_up() {
        let mut refresh = SummaryRefresh::default();
        assert!(refresh.request());
        assert!(!refresh.request());
        assert!(!refresh.request());
        assert!(refresh.finish());
        assert!(refresh.request());
        assert!(!refresh.finish());
    }

    fn profile(use_cases: &[&str], assigned_use_cases: &[&str]) -> ProfileInfo {
        ProfileInfo {
            profile_id: "profile".to_string(),
            model_id: "model".to_string(),
            runtime_id: "runtime".to_string(),
            artifact_path: "/tmp/model".to_string(),
            use_cases: use_cases.iter().map(|value| value.to_string()).collect(),
            specializations: Some(Vec::new()),
            runtime_images: Vec::new(),
            assigned_use_cases: assigned_use_cases
                .iter()
                .map(|value| value.to_string())
                .collect(),
            installed_at: String::new(),
            size_bytes: 0,
            source: "user".to_string(),
        }
    }

    #[test]
    fn ready_task_count_requires_assignment_and_profile_support() {
        let profiles = vec![profile(
            &["speech.transcribe"],
            &["speech.transcribe", "speech.translate"],
        )];

        assert_eq!(ready_task_count(&profiles), 1);
    }

    #[hegel::test]
    fn ready_task_count_matches_generated_supported_assigned_intersection(tc: TestCase) {
        let supported = tc.draw(
            gs::vecs(gs::sampled_from(
                USE_CASES
                    .iter()
                    .map(|use_case| use_case.to_string())
                    .collect::<Vec<_>>(),
            ))
            .max_size(USE_CASES.len()),
        );
        let assigned = tc.draw(
            gs::vecs(gs::sampled_from(
                USE_CASES
                    .iter()
                    .map(|use_case| use_case.to_string())
                    .collect::<Vec<_>>(),
            ))
            .max_size(USE_CASES.len()),
        );
        let supported_refs = supported.iter().map(String::as_str).collect::<Vec<_>>();
        let assigned_refs = assigned.iter().map(String::as_str).collect::<Vec<_>>();
        let expected = USE_CASES
            .iter()
            .filter(|use_case| {
                supported_refs.contains(use_case) && assigned_refs.contains(use_case)
            })
            .count();

        assert_eq!(
            ready_task_count(&[profile(&supported_refs, &assigned_refs)]),
            expected
        );
    }
}
