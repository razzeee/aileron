use super::{LiveList, OperationQueue, RefreshGeneration};
use aileron_varlink::aileron_Permissions::{AppPermission, VarlinkClient, VarlinkClientInterface};
use chrono::{DateTime, Local, TimeZone};
use gtk4::ListBox;
use gtk4::prelude::*;
use libadwaita::prelude::*;
use libadwaita::{AlertDialog, PreferencesGroup, PreferencesPage, SwitchRow};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

pub struct PermissionsPage;

#[derive(Debug)]
pub enum PermissionsMsg {
    Refresh,
}

struct PermissionRow {
    widget: SwitchRow,
    handler: glib::SignalHandlerId,
}

pub struct PermissionsWidgets {
    apps: RefCell<BTreeMap<String, AppGroup>>,
    content: gtk4::Box,
    status: libadwaita::StatusPage,
    refresh: RefreshGeneration,
    operations: OperationQueue,
}

struct AppGroup {
    group: PreferencesGroup,
    rows: LiveList<PermissionRow>,
}

impl SimpleComponent for PermissionsPage {
    type Init = ();
    type Input = PermissionsMsg;
    type Output = ();
    type Widgets = Rc<PermissionsWidgets>;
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
        widgets
            .content
            .connect_map(move |_| sender.input(PermissionsMsg::Refresh));
        ComponentParts {
            model: PermissionsPage,
            widgets,
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _sender: ComponentSender<Self>) {
        widgets.reload();
    }
}

fn build_page(page: &PreferencesPage) -> Rc<PermissionsWidgets> {
    let group = PreferencesGroup::new();
    let content = gtk4::Box::new(gtk4::Orientation::Vertical, 24);
    let status = libadwaita::StatusPage::builder()
        .icon_name("system-lock-screen-symbolic")
        .title("Loading Permissions")
        .build();
    status.add_css_class("compact");
    content.append(&status);
    group.add(&content);
    page.add(&group);
    Rc::new(PermissionsWidgets {
        apps: RefCell::default(),
        content,
        status,
        refresh: RefreshGeneration::default(),
        operations: OperationQueue::default(),
    })
}

fn permissions_client() -> anyhow::Result<VarlinkClient> {
    Ok(VarlinkClient::new(
        aileron_ipc::client::connect_with_timeout(std::time::Duration::from_secs(3))?,
    ))
}

impl PermissionsWidgets {
    fn reload(self: &Rc<Self>) {
        let generation = self.refresh.begin();
        let page = Rc::clone(self);
        self.operations.submit(async move {
            if !page.refresh.is_current(generation) || !page.content.is_mapped() {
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
            if page.refresh.is_current(generation) && page.content.is_mapped() {
                page.render(result);
            }
        });
    }

    fn render(self: &Rc<Self>, result: anyhow::Result<Vec<AppPermission>>) {
        let mut permissions = match result {
            Ok(permissions) if !permissions.is_empty() => permissions,
            other => {
                let row = &self.status;
                match other {
                    Ok(_) => {
                        row.set_title("No App Decisions Yet");
                        row.set_description(Some(
                            "Apps appear here after you respond to a permission request.",
                        ));
                    }
                    Err(error) => {
                        row.set_title("Permissions Unavailable");
                        row.set_description(Some(&glib::markup_escape_text(&error.to_string())));
                    }
                }
                Vec::new()
            }
        };
        permissions.sort_by(|a, b| (&a.app_id, &a.capability).cmp(&(&b.app_id, &b.capability)));
        self.status.set_visible(permissions.is_empty());
        let mut old = self.apps.take();
        let mut apps = self.apps.borrow_mut();
        let mut previous: gtk4::Widget = self.status.clone().upcast();
        let installed_apps = std::cell::OnceCell::new();
        for decisions in permissions.chunk_by(|a, b| a.app_id == b.app_id) {
            let id = &decisions[0].app_id;
            let app = old.remove(id).unwrap_or_else(|| {
                let group = PreferencesGroup::new();
                let desktop_id = format!("{id}.desktop");
                let info = installed_apps
                    .get_or_init(gio::AppInfo::all)
                    .iter()
                    .find(|app| app.id().as_deref() == Some(desktop_id.as_str()));
                if let Some(info) = info {
                    group.set_title(&info.display_name());
                    group.set_description(Some(id));
                } else {
                    group.set_title(id);
                }
                let list = ListBox::builder()
                    .css_classes(["boxed-list"])
                    .selection_mode(gtk4::SelectionMode::None)
                    .build();
                group.add(&list);
                self.content.insert_child_after(&group, Some(&previous));
                AppGroup {
                    group,
                    rows: LiveList::new(&list),
                }
            });
            let items = decisions
                .iter()
                .map(|p| (p.capability.clone(), p))
                .collect();
            app.rows.refresh(
                items,
                |perm| {
                    let row = self.create_row(&perm.app_id, &perm.capability);
                    (row.widget.clone().upcast(), row)
                },
                |row, perm| {
                    row.widget.block_signal(&row.handler);
                    row.widget.set_active(perm.allowed);
                    row.widget.unblock_signal(&row.handler);
                    let last_used = perm
                        .last_used
                        .as_ref()
                        .map(|t| format!("Last used {}", format_local_time(t)))
                        .unwrap_or_default();
                    row.widget.set_subtitle(&last_used);
                },
            );
            previous = app.group.clone().upcast();
            apps.insert(id.clone(), app);
        }
        for app in old.into_values() {
            self.content.remove(&app.group);
        }
    }

    fn create_row(self: &Rc<Self>, app_id: &str, capability: &str) -> PermissionRow {
        let widget = SwitchRow::builder()
            .use_markup(false)
            .title(capability_label(capability))
            .build();
        let app_id = app_id.to_owned();
        let capability = capability.to_owned();
        let weak = Rc::downgrade(self);
        let handler = widget.connect_active_notify(move |switch| {
            if let Some(page) = weak.upgrade() {
                page.set_permission(app_id.clone(), capability.clone(), switch.is_active());
            }
        });
        PermissionRow { widget, handler }
    }

    fn set_permission(self: &Rc<Self>, app_id: String, capability: String, allowed: bool) {
        let list = self.content.clone();
        self.operations.submit(async move {
            let result = gio::spawn_blocking(move || -> anyhow::Result<()> {
                permissions_client()?
                    .set_app_permission(app_id, capability, allowed, None)
                    .call()?;
                Ok(())
            })
            .await
            .unwrap_or_else(|_| Err(anyhow::anyhow!("Could not update permission.")));
            if let Err(reason) = result {
                let dialog = AlertDialog::builder()
                    .heading("Permission update failed")
                    .body(reason.to_string())
                    .build();
                dialog.add_response("close", "Close");
                dialog.set_close_response("close");
                dialog.present(list.root().and_downcast::<gtk4::Window>().as_ref());
            }
        });
        self.reload();
    }
}

fn capability_label(capability: &str) -> &str {
    match capability {
        "language.generate" => "Generate Text",
        "language.embed" => "Compute Text Embeddings",
        "speech.transcribe" => "Transcribe Speech",
        "speech.translate" => "Translate Speech Into English",
        "speech.synthesize" => "Synthesize Speech",
        "vision.image_to_text" => "Generate Text From Images",
        "language.audio_input" => "Use Audio in Language Prompts",
        "vision.detect" => "Detect Objects in Images",
        "vision.segment" => "Segment Objects in Images",
        "vision.depth" => "Estimate Depth in Images",
        other => other,
    }
}

pub(super) fn format_local_time(timestamp: &str) -> String {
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
    #[ignore = "requires a graphical session"]
    fn reloading_decisions_preserves_keyboard_focus() {
        libadwaita::init().unwrap();
        let view = PreferencesPage::new();
        let window = gtk4::Window::builder().child(&view).build();
        let page = build_page(&view);
        let decision = |app: &str, allowed| AppPermission {
            app_id: app.into(),
            capability: "language.generate".into(),
            last_used: None,
            allowed,
        };
        page.render(Ok(vec![decision("A", true), decision("B", false)]));
        window.present();
        let first = |id: &str| page.apps.borrow()[id].rows.list.row_at_index(0).unwrap();
        let row = first("B");
        assert!(row.grab_focus());
        let focus = gtk4::prelude::RootExt::focus(&window).unwrap();
        page.render(Ok(vec![decision("B", true), decision("A", false)]));
        assert_eq!(gtk4::prelude::RootExt::focus(&window), Some(focus.clone()));
        assert_eq!(first("B"), row);
        assert!(row.downcast::<SwitchRow>().unwrap().is_active());
        assert!(!first("A").downcast::<SwitchRow>().unwrap().is_active());
        let mut speech = decision("B", false);
        speech.capability = "speech.transcribe".into();
        page.render(Ok(vec![speech, decision("B", true)]));
        assert!(!page.apps.borrow().contains_key("A"));
        assert!(page.apps.borrow()["B"].rows.list.row_at_index(1).is_some());
        assert_eq!(gtk4::prelude::RootExt::focus(&window), Some(focus));
        page.render(Ok(Vec::new()));
        assert!(page.apps.borrow().is_empty());
        assert!(page.status.is_visible());
        page.render(Err(anyhow::anyhow!("Daemon unavailable")));
        assert_eq!(page.status.title(), "Permissions Unavailable");
        page.render(Ok(vec![decision("A", true)]));
        assert!(!page.status.is_visible());
        assert!(first("A").downcast::<SwitchRow>().unwrap().is_active());
        window.close();
    }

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
