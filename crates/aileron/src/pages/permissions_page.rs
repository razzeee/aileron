use super::{OperationQueue, RefreshGeneration};
use aileron_varlink::aileron_Permissions::{AppPermission, VarlinkClient, VarlinkClientInterface};
use chrono::{DateTime, Local, TimeZone};
use gtk4::ListBox;
use gtk4::prelude::*;
use libadwaita::prelude::*;
use libadwaita::{ActionRow, AlertDialog, PreferencesGroup, PreferencesPage, SwitchRow};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};

pub struct PermissionsPage;

#[derive(Debug)]
pub enum PermissionsMsg {
    Refresh,
}

pub struct PermissionsWidgets {
    list_box: ListBox,
    refresh: RefreshGeneration,
    operations: OperationQueue,
}

impl SimpleComponent for PermissionsPage {
    type Init = ();
    type Input = PermissionsMsg;
    type Output = ();
    type Widgets = PermissionsWidgets;
    type Root = PreferencesPage;

    fn init_root() -> Self::Root {
        PreferencesPage::new()
    }

    fn init(
        (): Self::Init,
        page: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let list_box = build_page(&page);
        list_box.connect_map(move |_| sender.input(PermissionsMsg::Refresh));
        ComponentParts {
            model: PermissionsPage,
            widgets: PermissionsWidgets {
                list_box,
                refresh: RefreshGeneration::default(),
                operations: OperationQueue::default(),
            },
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _sender: ComponentSender<Self>) {
        refresh_permissions(&widgets.list_box, &widgets.refresh, &widgets.operations);
    }
}

fn build_page(page: &PreferencesPage) -> ListBox {
    let group = PreferencesGroup::new();
    group.set_title("App permissions");
    group.set_description(Some("Choose which model capabilities each app can use."));

    let list_box = ListBox::new();
    list_box.set_selection_mode(gtk4::SelectionMode::None);
    list_box.add_css_class("boxed-list");

    group.add(&list_box);

    page.add(&group);
    list_box
}

fn permissions_client() -> anyhow::Result<VarlinkClient> {
    Ok(VarlinkClient::new(
        aileron_ipc::client::connect_with_timeout(std::time::Duration::from_secs(3))?,
    ))
}

fn refresh_permissions(
    list_box: &ListBox,
    refresh: &RefreshGeneration,
    operations: &OperationQueue,
) {
    if !list_box.is_mapped() {
        return;
    }
    let generation = refresh.begin();
    let refresh = refresh.clone();
    let list_box = list_box.clone();
    let queue = operations.clone();
    operations.submit(async move {
        if !refresh.is_current(generation) || !list_box.is_mapped() {
            return;
        }
        let result = gio::spawn_blocking(|| {
            Ok(permissions_client()?
                .list_app_permissions()
                .call()?
                .permissions)
        })
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("Could not load permissions.")));
        if refresh.is_current(generation) && list_box.is_mapped() {
            render_permissions(&list_box, result, &refresh, &queue);
        }
    });
}

fn render_permissions(
    list_box: &ListBox,
    result: anyhow::Result<Vec<AppPermission>>,
    refresh: &RefreshGeneration,
    operations: &OperationQueue,
) {
    while let Some(child) = list_box.first_child() {
        list_box.remove(&child);
    }

    match result {
        Ok(permissions) => {
            if permissions.is_empty() {
                let row = ActionRow::new();
                row.set_title("No permissions recorded");
                row.set_subtitle(
                    "App decisions appear here after you respond to a permission request.",
                );
                list_box.append(&row);
                return;
            }
            for perm in permissions {
                let row = SwitchRow::builder()
                    .title(match perm.capability.as_str() {
                        "language.generate" => "Generate text",
                        "language.embed" => "Compute text embeddings",
                        "speech.transcribe" => "Transcribe speech",
                        "speech.translate" => "Translate speech into English",
                        "speech.synthesize" => "Synthesize speech",
                        "vision.image_to_text" => "Generate text from images",
                        "language.audio_input" => "Use audio in language prompts",
                        "vision.detect" => "Detect objects in images",
                        "vision.segment" => "Segment objects in images",
                        "vision.depth" => "Estimate depth in images",
                        other => other,
                    })
                    .active(perm.allowed)
                    .build();
                let subtitle = match &perm.last_used {
                    Some(lu) => format!(
                        "{} — last used (local): {}",
                        perm.app_id,
                        format_local_time(lu)
                    ),
                    None => perm.app_id.clone(),
                };
                row.set_subtitle(&subtitle);

                let app_id = perm.app_id.clone();
                let capability = perm.capability.clone();
                let permissions_list = list_box.downgrade();
                let refresh = refresh.clone();
                let operations = operations.clone();
                row.connect_active_notify(move |switch| {
                    let Some(list) = permissions_list.upgrade() else {
                        return;
                    };
                    refresh.begin();
                    let allowed = switch.is_active();
                    let app_id = app_id.clone();
                    let capability = capability.clone();
                    let refresh = refresh.clone();
                    let queue = operations.clone();
                    operations.submit(async move {
                        let result = gio::spawn_blocking(move || -> anyhow::Result<()> {
                            permissions_client()?
                                .set_app_permission(app_id, capability, allowed, None)
                                .call()?;
                            Ok(())
                        })
                        .await
                        .unwrap_or_else(|_| Err(anyhow::anyhow!("Could not update permission.")));
                        if let Err(reason) = result {
                            refresh_permissions(&list, &refresh, &queue);
                            let dialog = AlertDialog::builder()
                                .heading("Permission update failed")
                                .body(reason.to_string())
                                .build();
                            dialog.add_response("close", "Close");
                            dialog.set_close_response("close");
                            dialog.present(list.root().and_downcast::<gtk4::Window>().as_ref());
                        }
                    });
                });
                list_box.append(&row);
            }
        }
        Err(e) => {
            let row = ActionRow::new();
            row.set_title("Permissions unavailable");
            row.set_subtitle(&e.to_string());
            list_box.append(&row);
        }
    }
}

fn format_local_time(timestamp: &str) -> String {
    format_time_in(timestamp, &Local).unwrap_or_else(|| timestamp.to_string())
}

fn format_time_in<Tz>(timestamp: &str, timezone: &Tz) -> Option<String>
where
    Tz: TimeZone,
    Tz::Offset: std::fmt::Display,
{
    DateTime::parse_from_rfc3339(timestamp)
        .map(|dt| {
            dt.with_timezone(timezone)
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn formats_rfc3339_timestamp_in_requested_timezone() {
        let timezone = FixedOffset::east_opt(2 * 60 * 60).unwrap();

        assert_eq!(
            format_time_in("2026-06-11T22:39:36Z", &timezone).as_deref(),
            Some("2026-06-12 00:39:36")
        );
    }

    #[hegel::test]
    fn preserves_generated_unparseable_timestamps(tc: TestCase) {
        let timestamp = tc.draw(gs::sampled_from(vec![
            "not a timestamp".to_string(),
            "2026-99-99T99:99:99Z".to_string(),
            "yesterday".to_string(),
        ]));

        assert_eq!(format_local_time(&timestamp), timestamp);
    }
}
