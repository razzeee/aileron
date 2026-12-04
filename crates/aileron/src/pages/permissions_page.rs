use super::{OperationQueue, RefreshGeneration};
use aileron_varlink::aileron_Permissions::{AppPermission, VarlinkClient, VarlinkClientInterface};
use chrono::{DateTime, Local, TimeZone};
use gtk4::ListBox;
use gtk4::prelude::*;
use libadwaita::prelude::*;
use libadwaita::{ActionRow, AlertDialog, PreferencesGroup, PreferencesPage, SwitchRow};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};
use std::{cell::RefCell, collections::HashMap, rc::Rc};

pub struct PermissionsPage;

#[derive(Debug)]
pub enum PermissionsMsg {
    Refresh,
}

type PermissionKey = (String, String);

struct PermissionRow {
    widget: SwitchRow,
    handler: glib::SignalHandlerId,
}

pub struct PermissionsWidgets {
    rows: RefCell<HashMap<PermissionKey, PermissionRow>>,
    list_box: ListBox,
    refresh: RefreshGeneration,
    operations: OperationQueue,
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
        let list_box = build_page(&page);
        list_box.connect_map(move |_| sender.input(PermissionsMsg::Refresh));
        ComponentParts {
            model: PermissionsPage,
            widgets: Rc::new(PermissionsWidgets {
                rows: RefCell::default(),
                list_box,
                refresh: RefreshGeneration::default(),
                operations: OperationQueue::default(),
            }),
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _sender: ComponentSender<Self>) {
        widgets.reload();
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

impl PermissionsWidgets {
    fn reload(self: &Rc<Self>) {
        let generation = self.refresh.begin();
        let page = Rc::clone(self);
        self.operations.submit(async move {
            if !page.refresh.is_current(generation) || !page.list_box.is_mapped() {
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
            if page.refresh.is_current(generation) && page.list_box.is_mapped() {
                page.render(result);
            }
        });
    }

    fn render(self: &Rc<Self>, result: anyhow::Result<Vec<AppPermission>>) {
        let permissions = match result {
            Ok(permissions) if !permissions.is_empty() => permissions,
            other => {
                let row = ActionRow::new();
                match other {
                    Ok(_) => {
                        row.set_title("No permissions recorded");
                        row.set_subtitle(
                            "App decisions appear here after you respond to a permission request.",
                        );
                    }
                    Err(error) => {
                        row.set_title("Permissions unavailable");
                        row.set_use_markup(false);
                        row.set_subtitle(&error.to_string());
                    }
                }
                self.list_box.set_placeholder(Some(&row));
                Vec::new()
            }
        };
        let mut old = self.rows.take();
        let mut rows = self.rows.borrow_mut();
        for perm in permissions {
            let key = (perm.app_id, perm.capability);
            let row = old.remove(&key).unwrap_or_else(|| {
                let row = self.create_row(&key);
                self.list_box.append(&row.widget);
                row
            });
            row.widget.block_signal(&row.handler);
            row.widget.set_active(perm.allowed);
            row.widget.unblock_signal(&row.handler);
            let subtitle = match perm.last_used {
                Some(time) => format!(
                    "{} — last used (local): {}",
                    key.0,
                    format_local_time(&time)
                ),
                None => key.0.clone(),
            };
            row.widget.set_subtitle(&subtitle);
            rows.insert(key, row);
        }
        for row in old.into_values() {
            self.list_box.remove(&row.widget);
        }
    }

    fn create_row(self: &Rc<Self>, key: &PermissionKey) -> PermissionRow {
        let (app_id, capability) = key.clone();
        let widget = SwitchRow::builder()
            .use_markup(false)
            .title(match capability.as_str() {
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
            .build();
        let weak = Rc::downgrade(self);
        let handler = widget.connect_active_notify(move |switch| {
            if let Some(page) = weak.upgrade() {
                page.set_permission(app_id.clone(), capability.clone(), switch.is_active());
            }
        });
        PermissionRow { widget, handler }
    }

    fn set_permission(self: &Rc<Self>, app_id: String, capability: String, allowed: bool) {
        let list = self.list_box.clone();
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
    #[ignore = "requires a graphical session"]
    fn reloading_decisions_preserves_keyboard_focus() {
        libadwaita::init().unwrap();
        let list_box = ListBox::new();
        let window = gtk4::Window::builder().child(&list_box).build();
        let page = Rc::new(PermissionsWidgets {
            rows: RefCell::default(),
            list_box,
            refresh: RefreshGeneration::default(),
            operations: OperationQueue::default(),
        });
        let decision = |app: &str, allowed| AppPermission {
            app_id: app.into(),
            capability: "language.generate".into(),
            last_used: None,
            allowed,
        };
        page.render(Ok(vec![decision("A", true), decision("B", false)]));
        window.present();
        let row = page.list_box.row_at_index(1).unwrap();
        assert!(row.grab_focus());
        let focus = gtk4::prelude::RootExt::focus(&window).unwrap();
        page.render(Ok(vec![decision("B", true), decision("A", false)]));
        assert_eq!(gtk4::prelude::RootExt::focus(&window), Some(focus));
        assert_eq!(page.list_box.row_at_index(1), Some(row.clone()));
        assert!(row.downcast::<SwitchRow>().unwrap().is_active());
        assert!(
            !page
                .list_box
                .row_at_index(0)
                .unwrap()
                .downcast::<SwitchRow>()
                .unwrap()
                .is_active()
        );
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
