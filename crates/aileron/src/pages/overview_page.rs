use aileron_varlink::SUPPORTED_USE_CASES as USE_CASES;
use gtk4::prelude::*;
use gtk4::{Box, Button, Image, Label, ListBox, Orientation};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, PreferencesGroup, PreferencesPage};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};

use super::active_installs::ActiveInstalls;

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
    title: Label,
    description: Label,
    setup: Button,
    downloads_value: Label,
    runtimes_value: Label,
    sessions_value: Label,
    permissions_value: Label,
    details: ListBox,
}

#[derive(Clone, Debug, Default)]
pub struct OverviewSummary {
    profiles: Option<ProfileCounts>,
    active_downloads: Option<usize>,
    runtime_images: Option<i64>,
    active_sessions: Option<usize>,
    permissions: Option<usize>,
    errors: Vec<String>,
}

#[derive(Clone, Copy, Debug)]
struct ProfileCounts {
    installed: usize,
    assigned_tasks: usize,
    missing_runtime: bool,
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
        let widgets = build_page(&page);
        page.connect_map(move |_| sender.input(OverviewMsg::Refresh));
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
        let Some(summary) = &self.summary else {
            return;
        };
        let (title, description, action, destination) = match summary.profiles {
            None => (
                "Model Setup Unavailable".into(),
                "See Diagnostics below for details.",
                "",
                "",
            ),
            Some(ProfileCounts { installed: 0, .. }) => (
                "Set Up Your First Model".into(),
                "Install a profile so apps can use a model offline.",
                "Browse Profiles",
                "library",
            ),
            Some(ProfileCounts {
                assigned_tasks: 0, ..
            }) => (
                "Assign Your First Task".into(),
                "Choose an installed profile for the task you want apps to use.",
                "Assign Tasks",
                "tasks",
            ),
            Some(ProfileCounts {
                assigned_tasks,
                missing_runtime,
                ..
            }) => (
                format!("{assigned_tasks} of {} Tasks Assigned", USE_CASES.len()),
                if missing_runtime {
                    "Open tasks marked “Runtime missing” to reinstall their runtimes."
                } else {
                    "Apps can request these tasks using the models you chose for this computer."
                },
                "Manage Tasks",
                "tasks",
            ),
        };
        widgets.title.set_text(&title);
        widgets.description.set_text(description);
        widgets.setup.set_visible(!action.is_empty());
        widgets.setup.set_label(action);
        widgets
            .setup
            .set_action_target_value(Some(&destination.to_variant()));
        for (label, value) in [
            (
                &widgets.downloads_value,
                summary.active_downloads.map(|n| n.to_string()),
            ),
            (
                &widgets.runtimes_value,
                summary.runtime_images.map(|n| n.to_string()),
            ),
            (
                &widgets.sessions_value,
                summary.active_sessions.map(|n| n.to_string()),
            ),
            (
                &widgets.permissions_value,
                summary.permissions.map(|n| n.to_string()),
            ),
        ] {
            label.set_text(value.as_deref().unwrap_or("Unknown"));
        }
        clear_list(&widgets.details);
        widgets.details.set_visible(!summary.errors.is_empty());
        for error in &summary.errors {
            append_detail(&widgets.details, "Needs Attention", error);
        }
    }
}

fn build_page(page: &PreferencesPage) -> OverviewWidgets {
    let hero_group = PreferencesGroup::new();
    let hero = Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(8)
        .margin_bottom(8)
        .build();
    let art = Image::from_gicon(&gio::BytesIcon::new(&glib::Bytes::from_static(
        include_bytes!("../../data/flight.svg"),
    )));
    art.set_pixel_size(104);
    hero.append(&art);
    let title = Label::builder()
        .label("Checking model setup…")
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .css_classes(["title-1"])
        .build();
    let description = Label::builder()
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .max_width_chars(52)
        .halign(gtk4::Align::Center)
        .build();
    let setup = Button::builder()
        .visible(false)
        .halign(gtk4::Align::Center)
        .margin_top(6)
        .css_classes(["pill", "suggested-action"])
        .action_name("win.visit")
        .action_target(&"library".to_variant())
        .build();
    hero.append(&title);
    hero.append(&description);
    hero.append(&setup);
    hero_group.add(&hero);
    page.add(&hero_group);

    let group = PreferencesGroup::new();
    group.set_title("On This Computer");
    let sessions_value =
        destination_row(&group, "Active Sessions", "system-run-symbolic", "activity");
    let permissions_value = destination_row(
        &group,
        "App Permissions",
        "system-lock-screen-symbolic",
        "permissions",
    );
    let downloads_value = destination_row(
        &group,
        "Active Downloads",
        "folder-download-symbolic",
        "downloads",
    );
    let runtimes_value = destination_row(
        &group,
        "Runtime Images",
        "applications-system-symbolic",
        "runtimes",
    );
    page.add(&group);

    let diagnostics = PreferencesGroup::builder()
        .title("Diagnostics")
        .description("Check the portal, daemon and task availability without running a model.")
        .build();
    let details = ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .visible(false)
        .build();
    diagnostics.add(&details);
    let copy = libadwaita::ButtonRow::builder()
        .title("Copy Diagnostics")
        .start_icon_name("edit-copy-symbolic")
        .build();
    diagnostics.add(&copy);
    page.add(&diagnostics);
    let diagnostics = diagnostics.downgrade();
    copy.connect_activated(move |button| {
        let Some(diagnostics) = diagnostics.upgrade() else {
            return;
        };
        button.set_sensitive(false);
        button.set_title("Checking Local Setup…");
        let button = button.clone();
        glib::spawn_future_local(async move {
            match gio::spawn_blocking(aileronctl::doctor).await {
                Ok(report) => {
                    button.clipboard().set_text(&report.text);
                    diagnostics.set_description(Some("Diagnostics copied to the clipboard."));
                }
                Err(_) => {
                    diagnostics.set_description(Some("Could not collect diagnostics. Try again."))
                }
            }
            button.set_title("Copy Diagnostics");
            button.set_sensitive(true);
        });
    });

    OverviewWidgets {
        title,
        description,
        setup,
        downloads_value,
        runtimes_value,
        sessions_value,
        permissions_value,
        details,
    }
}

fn destination_row(group: &PreferencesGroup, title: &str, icon: &str, destination: &str) -> Label {
    let row = ActionRow::builder()
        .title(title)
        .activatable(true)
        .action_name("win.visit")
        .action_target(&destination.to_variant())
        .build();
    let value = Label::new(Some("…"));
    row.add_prefix(&Image::from_icon_name(icon));
    row.add_suffix(&value);
    row.add_suffix(&Image::from_icon_name("go-next-symbolic"));
    group.add(&row);
    value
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
                    summary.profiles = Some(profile_counts(&reply.profiles));
                }
                Err(e) => summary.errors.push(format!("Profiles unavailable: {e}")),
            }
            match client.list_installs().call() {
                Ok(reply) => {
                    summary.active_downloads =
                        Some(ActiveInstalls::new(reply.installs).records().len());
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
                Ok(reply) => summary.active_sessions = Some(reply.sessions.len()),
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
                Ok(reply) => summary.permissions = Some(reply.permissions.len()),
                Err(e) => summary.errors.push(format!("Permissions unavailable: {e}")),
            }
        }
        Err(e) => summary
            .errors
            .push(format!("Permission service unavailable: {e}")),
    }

    summary
}

fn profile_counts(profiles: &[aileron_varlink::aileron_Models::ProfileInfo]) -> ProfileCounts {
    let mut counts = ProfileCounts {
        installed: profiles.len(),
        assigned_tasks: 0,
        missing_runtime: false,
    };
    for &task in USE_CASES {
        if let Some(profile) = profiles.iter().find(|p| {
            p.use_cases.iter().any(|supported| supported == task)
                && p.assigned_use_cases.iter().any(|assigned| assigned == task)
        }) {
            counts.assigned_tasks += 1;
            counts.missing_runtime |= profile.runtime_missing == Some(true);
        }
    }
    counts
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
            can_check_updates: None,
            can_recover_source: None,
            runtime_missing: None,
            installed_candidate_variants: None,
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
        let mut profiles = vec![profile(
            &["speech.transcribe"],
            &["speech.transcribe", "speech.translate"],
        )];

        assert_eq!(profile_counts(&profiles).assigned_tasks, 1);
        assert!(!profile_counts(&profiles).missing_runtime);
        profiles[0].runtime_missing = Some(true);
        assert_eq!(profile_counts(&profiles).assigned_tasks, 1);
        assert!(profile_counts(&profiles).missing_runtime);
        profiles[0].assigned_use_cases.remove(0);
        assert!(!profile_counts(&profiles).missing_runtime);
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
            profile_counts(&[profile(&supported_refs, &assigned_refs)]).assigned_tasks,
            expected
        );
    }
}
