use super::active_installs::ActiveInstalls;
use std::rc::Rc;

use aileron_varlink::aileron_Models::{OciRuntimeImage, RuntimeDependency};
use gtk4::prelude::*;
use gtk4::{Label, ListBox};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, AlertDialog, PreferencesGroup, PreferencesPage};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};

use super::{LiveList, RefreshGeneration, source_label};

pub struct RuntimesPage;

#[derive(Debug)]
pub enum RuntimesMsg {
    Refresh,
}

pub struct RuntimesWidgets {
    list_box: Rc<RuntimeView>,
}

struct RuntimeList {
    images: Vec<OciRuntimeImage>,
    installs: ActiveInstalls,
    cache_bytes: Option<i64>,
}

impl SimpleComponent for RuntimesPage {
    type Init = ();
    type Input = RuntimesMsg;
    type Output = ();
    type Widgets = RuntimesWidgets;
    type Root = PreferencesPage;

    fn init_root() -> Self::Root {
        PreferencesPage::new()
    }

    fn init(
        (): Self::Init,
        page: Self::Root,
        _sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let list_box = build_page(&page);
        ComponentParts {
            model: RuntimesPage,
            widgets: RuntimesWidgets { list_box },
        }
    }

    fn update(&mut self, msg: Self::Input, _sender: ComponentSender<Self>) {
        match msg {
            RuntimesMsg::Refresh => {}
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, _sender: ComponentSender<Self>) {
        refresh_runtime_images(&widgets.list_box);
    }
}

fn build_page(page: &PreferencesPage) -> Rc<RuntimeView> {
    let group = PreferencesGroup::new();
    group.set_title("Installed Engines");
    group.set_description(Some(
        "Profiles can share an engine. Open one to see which profiles use it.",
    ));

    let storage = PreferencesGroup::builder().title("Storage").build();
    let cache = ActionRow::builder()
        .title("Shared Download Cache")
        .visible(false)
        .build();
    storage.add(&cache);
    let prune_button = libadwaita::ButtonRow::builder()
        .title("Remove Unused Runtime Images…")
        .start_icon_name("edit-clear-all-symbolic")
        .build();
    storage.add(&prune_button);

    let list_box = ListBox::new();
    list_box.set_selection_mode(gtk4::SelectionMode::None);
    list_box.add_css_class("boxed-list");

    group.add(&list_box);
    let list_box = Rc::new(RuntimeView {
        rows: LiveList::new(&list_box),
        cache,
        generation: RefreshGeneration::default(),
    });

    {
        let list_box = list_box.clone();
        prune_button.connect_activated(move |btn| {
            let window = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
            confirm_prune_unused_runtime_images(&list_box, window.as_ref());
        });
    }

    page.add(&group);
    page.add(&storage);
    list_box
}

fn refresh_runtime_images(list_box: &Rc<RuntimeView>) {
    if list_box.rows.list.first_child().is_none() {
        append_message(list_box, "Loading runtime images");
    }
    let generation = list_box.generation.begin();

    let list_box = list_box.clone();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || {
            use aileron_varlink::aileron_Models::VarlinkClientInterface;

            aileron_ipc::client::connect()
                .map_err(|e| e.to_string())
                .and_then(|conn| {
                    let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
                    let reply = client
                        .list_runtime_images()
                        .call()
                        .map_err(|e| e.to_string())?;
                    let installs = client
                        .list_installs()
                        .call()
                        .map(|reply| ActiveInstalls::new(reply.installs))
                        .map_err(|e| e.to_string())?;
                    Ok(RuntimeList {
                        images: reply.images,
                        installs,
                        cache_bytes: reply.cache_bytes,
                    })
                })
        })
        .await
        .map_err(|_| "Runtime image list task failed".to_string())
        .and_then(|result| result);

        if list_box.generation.is_current(generation) {
            render_runtime_images(&list_box, result);
        }
    });
}

fn render_runtime_images(list_box: &Rc<RuntimeView>, result: Result<RuntimeList, String>) {
    let mut items = Vec::new();
    list_box.cache.set_visible(false);
    match result {
        Ok(RuntimeList {
            images,
            installs,
            cache_bytes,
        }) => {
            if let Some(bytes) = cache_bytes.filter(|bytes| *bytes > 0) {
                list_box.cache.set_subtitle(&super::format_bytes(bytes));
                list_box.cache.set_visible(true);
            }
            if images.is_empty() {
                items.push((
                    RuntimeKey::Message("empty"),
                    RuntimeItem::Message(
                        "No runtime images installed".into(),
                        "Install a profile to download its runtime, or reinstall a missing runtime from Installed Profiles.".into(),
                    ),
                ));
            }
            let pending = images.iter().any(|image| {
                matches!(
                    image.update_status.as_str(),
                    "checking for updates" | "updating"
                ) || (image.source == "user"
                    && image.in_use
                    && image.removable_fallback != Some(true)
                    && image.removal_impact.is_none()
                    && list_box.rows.list.is_mapped())
            });
            let active_runtime_downloads = installs.runtime_downloads();
            for image in images {
                let active_download = active_runtime_downloads.get(image.image_ref.as_str());
                items.push((
                    RuntimeKey::Image {
                        runtime: image.runtime_id.clone(),
                        variant: image.variant.clone(),
                        id: image.image_id.clone(),
                        reference: image.image_ref.clone(),
                    },
                    RuntimeItem::Image(image, active_download.map(|d| d.status.clone())),
                ));
            }
            if runtime_list_should_refresh(pending, !active_runtime_downloads.is_empty()) {
                refresh_runtime_images_after_pending_work(list_box);
            } else if list_box.rows.list.root().is_some() {
                let _ = list_box
                    .rows
                    .list
                    .activate_action("win.refresh-updates", None);
            }
        }
        Err(e) => items.push((
            RuntimeKey::Message("error"),
            RuntimeItem::Message(format!("Error: {e}"), String::new()),
        )),
    }
    list_box.apply(items);
}

fn refresh_runtime_images_after_pending_work(list_box: &Rc<RuntimeView>) {
    let list_box = list_box.clone();
    let generation = list_box.generation.begin();
    glib::timeout_add_seconds_local(2, move || {
        if list_box.generation.is_current(generation) {
            refresh_runtime_images(&list_box);
        }
        glib::ControlFlow::Break
    });
}

fn runtime_list_should_refresh(has_pending_update_check: bool, has_active_download: bool) -> bool {
    has_pending_update_check || has_active_download
}

struct RuntimeView {
    rows: LiveList<RuntimeRow, RuntimeKey>,
    cache: ActionRow,
    generation: RefreshGeneration,
}

#[derive(Hash, Eq, PartialEq)]
enum RuntimeKey {
    Message(&'static str),
    Image {
        runtime: String,
        variant: String,
        id: String,
        reference: String,
    },
}

enum RuntimeItem {
    Message(String, String),
    Image(OciRuntimeImage, Option<String>),
}
enum RuntimeRow {
    Message(ActionRow),
    Image {
        row: libadwaita::ExpanderRow,
        size: Label,
        profiles: ActionRow,
        update: libadwaita::ButtonRow,
        remove: libadwaita::ButtonRow,
        removal: Rc<std::cell::RefCell<Removal>>,
    },
}
#[derive(Clone)]
enum Removal {
    Unused,
    Fallback,
    Profiles(Vec<RuntimeDependency>),
    Busy,
}

impl Removal {
    fn for_image(image: &OciRuntimeImage) -> Self {
        if !image.in_use {
            Self::Unused
        } else if image.removable_fallback == Some(true) {
            Self::Fallback
        } else if let Some(impact) = &image.removal_impact {
            Self::Profiles(impact.clone())
        } else {
            Self::Busy
        }
    }
}
impl RuntimeView {
    fn apply(self: &Rc<Self>, items: Vec<(RuntimeKey, RuntimeItem)>) {
        self.rows.refresh(
            items,
            |item| match item {
                RuntimeItem::Message(_, _) => {
                    let row = ActionRow::new();
                    (row.clone().upcast(), RuntimeRow::Message(row))
                }
                RuntimeItem::Image(image, _) => create_image_row(self, image),
            },
            |row, item| match (row, item) {
                (RuntimeRow::Message(row), RuntimeItem::Message(title, subtitle)) => {
                    row.set_title(title);
                    row.set_subtitle(subtitle);
                }
                (
                    RuntimeRow::Image {
                        row,
                        size,
                        profiles,
                        update,
                        remove,
                        removal,
                    },
                    RuntimeItem::Image(image, download),
                ) => {
                    let mode = Removal::for_image(image);
                    let busy = matches!(mode, Removal::Busy);
                    removal.replace(mode);
                    row.set_subtitle(&runtime_metadata(image, download.as_deref()));
                    size.set_label(&super::installed_size(image.size_bytes));
                    profiles.set_visible(!image.used_by_profiles.is_empty());
                    profiles.set_subtitle(&image.used_by_profiles.join("\n"));
                    let updating = download.is_some() || image.update_status == "updating";
                    update.set_visible(runtime_update_action_visible(image, updating));
                    let label = if updating {
                        "Updating…"
                    } else {
                        "Update Image"
                    };
                    if update.title() != label {
                        update.set_title(label);
                    }
                    update.set_sensitive(!updating);
                    remove.set_visible(image.source == "user");
                    remove.set_sensitive(!updating && !busy);
                    remove.set_title(if busy && !updating {
                        "Runtime Busy"
                    } else {
                        "Remove Runtime…"
                    });
                    remove.set_tooltip_text(
                        busy.then_some(
                            "Wait until the runtime is no longer running or installing.",
                        ),
                    );
                }
                _ => unreachable!("runtime row key changed kind"),
            },
        );
    }
}
pub(super) fn image_title(image: &OciRuntimeImage) -> String {
    let engine = if image.runtime_id.is_empty() {
        runtime_ref_label(&image.image_ref)
    } else {
        &image.runtime_id
    };
    let variant = match image.variant.as_str() {
        "cpu" => "CPU",
        "vulkan" => "Vulkan",
        "cuda" => "CUDA",
        "rocm" => "ROCm",
        "" => "Unknown variant",
        other => other,
    };
    format!("{engine} ({variant})")
}

fn create_image_row(
    list_box: &Rc<RuntimeView>,
    image: &OciRuntimeImage,
) -> (gtk4::ListBoxRow, RuntimeRow) {
    let row = libadwaita::ExpanderRow::builder()
        .use_markup(false)
        .title(image_title(image))
        .build();
    let size = Label::new(None);
    size.add_css_class("numeric");
    row.add_suffix(&size);
    let profiles = ActionRow::builder()
        .title("Used by Profiles")
        .use_markup(false)
        .build();
    row.add_row(&profiles);
    let reference = ActionRow::builder()
        .title("Image Reference")
        .use_markup(false)
        .subtitle(&image.image_ref)
        .build();
    row.add_row(&reference);
    let update = libadwaita::ButtonRow::builder()
        .title("Update Image")
        .build();
    let weak = Rc::downgrade(list_box);
    let image_ref = image.image_ref.clone();
    update.connect_activated(move |btn| {
        if let Some(view) = weak.upgrade() {
            btn.set_sensitive(false);
            update_runtime_image(&view, &image_ref);
        }
    });
    let remove = libadwaita::ButtonRow::builder()
        .title("Remove Runtime…")
        .build();
    remove.add_css_class("destructive-action");
    let weak = Rc::downgrade(list_box);
    let id = image.image_id.clone();
    let removal = Rc::new(std::cell::RefCell::new(Removal::Busy));
    let current = removal.clone();
    let name = image_title(image);
    remove.connect_activated(move |btn| {
        if let Some(view) = weak.upgrade() {
            confirm_remove_runtime_image(
                &view,
                &id,
                &name,
                current.borrow().clone(),
                btn.root().and_downcast::<gtk4::Window>().as_ref(),
            );
        }
    });
    row.add_row(&update);
    row.add_row(&remove);
    (
        row.clone().upcast(),
        RuntimeRow::Image {
            row,
            size,
            profiles,
            update,
            remove,
            removal,
        },
    )
}

fn runtime_metadata(image: &OciRuntimeImage, active_download: Option<&str>) -> String {
    let removable_fallback = image.removable_fallback == Some(true);
    let count = image.used_by_profiles.len();
    let usage = if count > 0 {
        let purpose = if removable_fallback {
            "fallback for"
        } else {
            "used by"
        };
        let noun = if count == 1 { "profile" } else { "profiles" };
        format!("{purpose} {count} {noun}")
    } else if image.in_use {
        "in use".to_string()
    } else {
        "unused".to_string()
    };
    let status = if let Some(download) = active_download {
        format!("updating · {download}")
    } else if image.update_status.is_empty() {
        "status unknown".to_string()
    } else {
        runtime_status_label(&image.update_status, &image.image_ref).to_string()
    };

    format!("{} · {usage} · {status}", source_label(&image.source))
}

fn runtime_update_action_visible(image: &OciRuntimeImage, has_active_download: bool) -> bool {
    image.source != "system" && (has_active_download || image.update_available)
}

fn runtime_ref_label(image_ref: &str) -> &str {
    if let Some((_, digest)) = image_ref.rsplit_once("@sha256:")
        && digest.len() == 64
        && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return &digest[..12];
    }
    image_ref
}

fn runtime_status_label<'a>(status: &'a str, image_ref: &str) -> &'a str {
    match status {
        "installed: update not checked" => "not checked",
        "not checkable" if image_ref.contains("@sha256:") => "updates unavailable (digest pinned)",
        "not checkable" => "updates unavailable",
        _ => status,
    }
}

fn update_runtime_image(list_box: &Rc<RuntimeView>, image_ref: &str) {
    append_message(list_box, "Updating runtime image");

    let list_box = list_box.clone();
    let image_ref = image_ref.to_string();
    glib::spawn_future_local(async move {
        match update_image(image_ref).await {
            Ok(()) => refresh_runtime_images(&list_box),
            Err(e) => append_message(&list_box, &format!("Update failed: {e}")),
        }
    });
}

pub(super) async fn update_image(image_ref: String) -> Result<(), String> {
    gio::spawn_blocking(move || {
        use aileron_varlink::aileron_Models::VarlinkClientInterface;

        aileron_ipc::client::connect()
            .map_err(|e| e.to_string())
            .and_then(|conn| {
                let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
                client
                    .update_runtime_image(image_ref)
                    .call()
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
    })
    .await
    .map_err(|_| "Runtime image update task failed".to_string())
    .and_then(|result| result)
}

fn prune_unused_runtime_images(list_box: &Rc<RuntimeView>) {
    append_message(list_box, "Removing unused runtime images");

    let list_box = list_box.clone();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || {
            use aileron_varlink::aileron_Models::VarlinkClientInterface;

            aileron_ipc::client::connect()
                .map_err(|e| e.to_string())
                .and_then(|conn| {
                    let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
                    client
                        .prune_unused_runtime_images()
                        .call()
                        .map_err(|e| e.to_string())
                })
        })
        .await
        .map_err(|_| "Runtime image cleanup task failed".to_string())
        .and_then(|result| result);

        match result {
            Ok(reply) => {
                refresh_runtime_images(&list_box);
                if !reply.errors.is_empty() {
                    let reason = reply
                        .errors
                        .iter()
                        .map(|error| format!("{}: {}", error.image_ref, error.reason))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let dialog = AlertDialog::builder()
                        .heading("Some runtime images could not be removed")
                        .body(&reason)
                        .build();
                    dialog.add_response("close", "Close");
                    dialog.set_close_response("close");
                    dialog.present(
                        list_box
                            .rows
                            .list
                            .root()
                            .and_downcast::<gtk4::Window>()
                            .as_ref(),
                    );
                }
            }
            Err(e) => {
                append_message(&list_box, &format!("Cleanup failed: {e}"));
            }
        }
    });
}

fn confirm_prune_unused_runtime_images(list_box: &Rc<RuntimeView>, window: Option<&gtk4::Window>) {
    let dialog = AlertDialog::builder()
        .heading("Remove unused runtime images?")
        .body("This removes Aileron runtime images that are not used by any installed profile.")
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("remove", "Remove");
    dialog.set_response_appearance("remove", libadwaita::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");

    let list_box = list_box.clone();
    dialog.connect_response(None, move |_, response| {
        if response == "remove" {
            prune_unused_runtime_images(&list_box);
        }
    });
    dialog.present(window);
}

fn remove_runtime_image(list_box: &Rc<RuntimeView>, image_id: &str, mode: Removal) {
    append_message(list_box, "Removing runtime image");

    let list_box = list_box.clone();
    let image_id = image_id.to_string();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || {
            use aileron_varlink::aileron_Models::VarlinkClientInterface;

            aileron_ipc::client::connect()
                .map_err(|e| e.to_string())
                .and_then(|conn| {
                    let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
                    let fallback = matches!(mode, Removal::Fallback).then_some(true);
                    let impact = if let Removal::Profiles(profiles) = mode {
                        Some(profiles)
                    } else {
                        None
                    };
                    client
                        .remove_runtime_image(image_id, fallback, impact)
                        .call()
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                })
        })
        .await
        .map_err(|_| "Runtime image remove task failed".to_string())
        .and_then(|result| result);

        match result {
            Ok(()) => refresh_runtime_images(&list_box),
            Err(e) => {
                refresh_runtime_images(&list_box);
                let dialog = AlertDialog::builder().heading("Could Not Remove Runtime")
                    .body(if e.contains("runtime image is in use") {
                        "The runtime is busy or its profiles have changed. Check the list and try again."
                    } else { &e }).build();
                dialog.add_response("ok", "OK");
                dialog.present(Some(&list_box.rows.list));
            }
        }
    });
}

fn confirm_remove_runtime_image(
    list_box: &Rc<RuntimeView>,
    image_id: &str,
    name: &str,
    mode: Removal,
    window: Option<&gtk4::Window>,
) {
    let body = match &mode {
        Removal::Busy => return,
        Removal::Fallback => {
            "The preferred runtime remains installed. If it fails to start, Aileron will no longer be able to try this fallback."
        }
        Removal::Unused => "This removes the selected runtime image from local storage.",
        Removal::Profiles(_) => {
            "Model files and assignments will stay on this computer. Profiles without another runtime will stop working until you reinstall the runtime in Installed Profiles."
        }
    };
    let dialog = AlertDialog::builder()
        .heading(format!("Remove {name}?"))
        .body(body)
        .build();
    if let Removal::Profiles(profiles) = &mode {
        let group = PreferencesGroup::builder()
            .title("Affected Profiles")
            .build();
        for profile in profiles {
            let tasks = profile
                .tasks
                .iter()
                .map(|task| super::models_page::task_name(task))
                .collect::<Vec<_>>()
                .join(", ");
            group.add(
                &ActionRow::builder()
                    .use_markup(false)
                    .title(&profile.profile_id)
                    .subtitle(if tasks.is_empty() {
                        "No assigned tasks"
                    } else {
                        &tasks
                    })
                    .build(),
            );
        }
        let scroll = gtk4::ScrolledWindow::builder()
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .propagate_natural_height(true)
            .max_content_height(240)
            .child(&group)
            .build();
        dialog.set_extra_child(Some(&scroll));
    }
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("remove", "Remove");
    dialog.set_response_appearance("remove", libadwaita::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");

    let list_box = list_box.clone();
    let image_id = image_id.to_string();
    dialog.connect_response(None, move |_, response| {
        if response == "remove" {
            remove_runtime_image(&list_box, &image_id, mode.clone());
        }
    });
    dialog.present(window);
}

fn append_message(list_box: &Rc<RuntimeView>, message: &str) {
    list_box.generation.begin();
    list_box.apply(vec![(
        RuntimeKey::Message("message"),
        RuntimeItem::Message(message.into(), String::new()),
    )]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::installed_size;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[hegel::test]
    fn formats_non_positive_runtime_image_sizes_as_unknown(tc: TestCase) {
        let bytes = tc.draw(gs::integers::<i64>().max_value(0));

        assert_eq!(installed_size(bytes), "unknown size");
    }

    #[hegel::test]
    fn formats_runtime_image_sizes_with_expected_units(tc: TestCase) {
        let bytes = tc.draw(gs::integers::<i64>().min_value(1).max_value(i64::MAX / 2));
        let formatted = installed_size(bytes);

        assert!(
            [" B", " KB", " MB", " GB", " TB"]
                .iter()
                .any(|unit| formatted.ends_with(unit)),
            "unexpected formatted size: {formatted}"
        );
        assert!(!formatted.contains("unknown"));
    }

    #[test]
    fn formats_runtime_image_size_boundaries() {
        assert_eq!(installed_size(512), "512 B");
        assert_eq!(installed_size(1_000_000), "1.0 MB");
    }

    fn unchecked_image() -> OciRuntimeImage {
        OciRuntimeImage {
            image_id: "runtime".to_string(),
            removable_fallback: None,
            removal_impact: None,
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            size_bytes: 1,
            in_use: true,
            used_by_profiles: vec!["profile".to_string()],
            update_available: false,
            update_status: "installed: update not checked".to_string(),
            source: "user".to_string(),
        }
    }

    #[test]
    fn preferred_runtime_requires_an_impact_preview() {
        let mut image = unchecked_image();
        assert!(matches!(Removal::for_image(&image), Removal::Busy));
        image.removal_impact = Some(vec![RuntimeDependency {
            profile_id: "profile".into(),
            tasks: vec!["language.translate".into()],
        }]);
        assert!(matches!(Removal::for_image(&image), Removal::Profiles(_)));
        image.removal_impact = None;
        image.removable_fallback = Some(true);
        assert!(matches!(Removal::for_image(&image), Removal::Fallback));
    }

    #[test]
    #[ignore = "requires a GTK display"]
    fn shared_image_keeps_both_runtime_rows() {
        libadwaita::init().unwrap();
        let view = build_page(&PreferencesPage::new());
        let first = unchecked_image();
        let second = OciRuntimeImage {
            runtime_id: "another-runtime".into(),
            ..first.clone()
        };
        let refresh = || {
            render_runtime_images(
                &view,
                Ok(RuntimeList {
                    images: vec![first.clone(), second.clone()],
                    installs: ActiveInstalls::default(),
                    cache_bytes: None,
                }),
            );
        };
        refresh();
        let rows = &view.rows.list;
        let first_row = rows.row_at_index(0).unwrap();
        let second_row = rows.row_at_index(1).unwrap();
        let expanded = first_row
            .clone()
            .downcast::<libadwaita::ExpanderRow>()
            .unwrap();
        expanded.set_expanded(true);
        refresh();
        assert_eq!(rows.row_at_index(0).unwrap(), first_row);
        assert_eq!(rows.row_at_index(1).unwrap(), second_row);
        assert!(expanded.is_expanded());
    }

    #[test]
    fn hides_update_action_for_unchecked_runtime_status() {
        let image = unchecked_image();

        assert!(!runtime_update_action_visible(&image, false));
        assert!(runtime_update_action_visible(&image, true));
    }

    #[test]
    fn shows_update_action_when_update_is_available() {
        let image = OciRuntimeImage {
            removable_fallback: None,
            removal_impact: None,
            image_id: "runtime".to_string(),
            image_ref: "ghcr.io/example/runtime:cpu".to_string(),
            runtime_id: "llm-vision-whisper".to_string(),
            variant: "cpu".to_string(),
            size_bytes: 1,
            in_use: true,
            used_by_profiles: vec!["profile".to_string()],
            update_available: true,
            update_status: "update available".to_string(),
            source: "user".to_string(),
        };

        assert!(runtime_update_action_visible(&image, false));
    }

    #[test]
    fn refreshes_while_runtime_work_is_pending() {
        assert!(runtime_list_should_refresh(true, false));
        assert!(runtime_list_should_refresh(false, true));
        assert!(!runtime_list_should_refresh(false, false));
    }

    #[test]
    fn runtime_status_label_distinguishes_unchecked_from_unavailable() {
        assert_eq!(
            runtime_status_label(
                "installed: update not checked",
                "registry.example/runtime:cpu"
            ),
            "not checked"
        );
        assert_eq!(
            runtime_status_label("not checkable", "localhost/runtime:cpu"),
            "updates unavailable"
        );
    }

    #[test]
    fn presents_digest_pinned_runtime() {
        let tagged = "ghcr.io/example/runtime:vulkan";
        let pinned = format!("{tagged}@sha256:{}", "0123456789abcdef".repeat(4));
        assert_eq!(runtime_ref_label(&pinned), "0123456789ab");
        assert_eq!(
            runtime_status_label("not checkable", &pinned),
            "updates unavailable (digest pinned)"
        );
        assert_eq!(
            runtime_status_label("system package", &pinned),
            "system package"
        );
        assert_eq!(runtime_ref_label(tagged), tagged);
    }
}
