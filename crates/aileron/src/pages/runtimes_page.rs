use std::collections::HashMap;
use std::rc::Rc;

use aileron_varlink::aileron_Models::{InstallStatus, OciRuntimeImage};
use gtk4::prelude::*;
use gtk4::{Box, Button, Label, ListBox, Orientation};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, AlertDialog, PreferencesGroup, PreferencesPage};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};

use super::{LiveList, RefreshGeneration, install_is_terminal_status, source_label};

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
    installs: Vec<InstallStatus>,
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
    group.set_title("Runtime Images");
    group.set_description(Some("Profiles share these local engines to run models."));

    let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    actions.set_halign(gtk4::Align::End);
    actions.set_valign(gtk4::Align::Center);
    let prune_button = Button::with_label("Remove unused");
    prune_button.set_valign(gtk4::Align::Center);
    prune_button.set_tooltip_text(Some(
        "Remove Aileron runtime images that are not used by any installed profile.",
    ));
    actions.append(&prune_button);
    group.set_header_suffix(Some(&actions));

    let list_box = ListBox::new();
    list_box.set_selection_mode(gtk4::SelectionMode::None);
    list_box.add_css_class("boxed-list");

    group.add(&list_box);
    let list_box = Rc::new(RuntimeView {
        rows: LiveList::new(&list_box),
        generation: RefreshGeneration::default(),
    });

    {
        let list_box = list_box.clone();
        prune_button.connect_clicked(move |btn| {
            let window = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
            confirm_prune_unused_runtime_images(&list_box, window.as_ref());
        });
    }

    page.add(&group);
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
                        .map(|reply| reply.installs)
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
    match result {
        Ok(RuntimeList {
            images,
            installs,
            cache_bytes,
        }) => {
            if let Some(bytes) = cache_bytes.filter(|bytes| *bytes > 0) {
                items.push((
                    RuntimeKey::Message("cache"),
                    RuntimeItem::Message(
                        format!("Shared download cache: {}", format_bytes(bytes)),
                        String::new(),
                    ),
                ));
            }
            if images.is_empty() {
                items.push((
                    RuntimeKey::Message("empty"),
                    RuntimeItem::Message(
                        "No runtime images installed".into(),
                        "Runtime images appear here after Aileron pulls a labeled OCI image."
                            .into(),
                    ),
                ));
            }
            let has_pending_update_check = images.iter().any(|image| {
                matches!(
                    image.update_status.as_str(),
                    "checking for updates" | "updating"
                )
            });
            let active_runtime_downloads = installs
                .into_iter()
                .filter(is_active_runtime_download)
                .map(|install| {
                    (
                        runtime_download_image_ref(&install.profile_id).to_string(),
                        install,
                    )
                })
                .collect::<HashMap<_, _>>();
            for image in images {
                let active_download = active_runtime_downloads.get(&image.image_ref);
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
            if runtime_list_should_refresh(
                has_pending_update_check,
                !active_runtime_downloads.is_empty(),
            ) {
                refresh_runtime_images_after_pending_work(list_box);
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
        metadata: Label,
        update: Button,
        remove: Button,
        fallback: Rc<std::cell::Cell<bool>>,
    },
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
                        metadata,
                        update,
                        remove,
                        fallback,
                    },
                    RuntimeItem::Image(image, download),
                ) => {
                    fallback.set(image.removable_fallback == Some(true));
                    metadata.set_label(&runtime_metadata(image, download.as_deref()));
                    let profiles = (!image.used_by_profiles.is_empty())
                        .then(|| image.used_by_profiles.join("\n"));
                    metadata.set_tooltip_text(profiles.as_deref());
                    let updating = download.is_some() || image.update_status == "updating";
                    update.set_visible(runtime_update_action_visible(image, updating));
                    let label = if updating { "Updating" } else { "Update" };
                    if update.label().as_deref() != Some(label) {
                        update.set_label(label);
                    }
                    update.set_sensitive(!updating);
                    remove
                        .set_visible((!image.in_use || fallback.get()) && image.source != "system");
                    remove.set_sensitive(!updating);
                }
                _ => unreachable!("runtime row key changed kind"),
            },
        );
    }
}
fn create_image_row(
    list_box: &Rc<RuntimeView>,
    image: &OciRuntimeImage,
) -> (gtk4::ListBoxRow, RuntimeRow) {
    let row = Box::new(Orientation::Horizontal, 18);
    row.set_margin_top(12);
    row.set_margin_bottom(12);
    row.set_margin_start(14);
    row.set_margin_end(14);

    let details = Box::new(Orientation::Vertical, 5);
    details.set_hexpand(true);

    let variant = if image.variant.is_empty() {
        "unknown".to_string()
    } else {
        image.variant.clone()
    };

    let title = Label::new(Some(&format!("{} ({variant})", image.runtime_id)));
    title.set_xalign(0.0);
    title.add_css_class("heading");
    details.append(&title);

    let image_ref = Label::new(Some(runtime_ref_label(&image.image_ref)));
    image_ref.set_tooltip_text(Some(&image.image_ref));
    image_ref.set_xalign(0.0);
    image_ref.set_wrap(true);
    image_ref.set_wrap_mode(gtk4::pango::WrapMode::Char);
    image_ref.add_css_class("dim-label");
    details.append(&image_ref);

    let metadata = Label::new(None);
    metadata.set_xalign(0.0);
    metadata.set_wrap(true);
    metadata.add_css_class("dim-label");
    details.append(&metadata);

    row.append(&details);

    let actions = Box::new(Orientation::Horizontal, 8);
    actions.set_valign(gtk4::Align::Center);
    actions.set_halign(gtk4::Align::End);

    let update = Button::with_label("Update");
    update.add_css_class("suggested-action");
    let weak = Rc::downgrade(list_box);
    let image_ref = image.image_ref.clone();
    update.connect_clicked(move |btn| {
        if let Some(view) = weak.upgrade() {
            btn.set_sensitive(false);
            update_runtime_image(&view, &image_ref);
        }
    });
    let remove = Button::with_label("Remove");
    remove.add_css_class("destructive-action");
    let weak = Rc::downgrade(list_box);
    let id = image.image_id.clone();
    let fallback = Rc::new(std::cell::Cell::new(false));
    let current_fallback = fallback.clone();
    remove.connect_clicked(move |btn| {
        if let Some(view) = weak.upgrade() {
            confirm_remove_runtime_image(
                &view,
                &id,
                current_fallback.get(),
                btn.root().and_downcast::<gtk4::Window>().as_ref(),
            );
        }
    });
    actions.append(&update);
    actions.append(&remove);
    row.append(&actions);
    (
        gtk4::ListBoxRow::builder().child(&row).build(),
        RuntimeRow::Image {
            metadata,
            update,
            remove,
            fallback,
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
            "in use by"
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

    format!(
        "{} · {} · {usage} · {status}",
        format_bytes(image.size_bytes),
        source_label(&image.source),
    )
}

fn is_active_runtime_download(install: &InstallStatus) -> bool {
    install.profile_id.starts_with("runtime:") && !install_is_terminal(install)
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
        "installed: update not checked" => "installed",
        "not checkable" if image_ref.contains("@sha256:") => "digest pinned",
        _ => status,
    }
}

fn install_is_terminal(install: &InstallStatus) -> bool {
    install_is_terminal_status(&install.status)
}

fn runtime_download_image_ref(profile_id: &str) -> &str {
    profile_id.strip_prefix("runtime:").unwrap_or(profile_id)
}

fn update_runtime_image(list_box: &Rc<RuntimeView>, image_ref: &str) {
    append_message(list_box, "Updating runtime image");

    let list_box = list_box.clone();
    let image_ref = image_ref.to_string();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || {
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
        .and_then(|result| result);

        match result {
            Ok(()) => refresh_runtime_images(&list_box),
            Err(e) => {
                append_message(&list_box, &format!("Update failed: {e}"));
            }
        }
    });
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

fn remove_runtime_image(list_box: &Rc<RuntimeView>, image_id: &str, fallback: bool) {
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
                    client
                        .remove_runtime_image(image_id, fallback.then_some(true))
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
                append_message(&list_box, &format!("Remove failed: {e}"));
            }
        }
    });
}

fn confirm_remove_runtime_image(
    list_box: &Rc<RuntimeView>,
    image_id: &str,
    fallback: bool,
    window: Option<&gtk4::Window>,
) {
    let dialog = AlertDialog::builder()
        .heading("Remove runtime image?")
        .body(if fallback {
            "The preferred runtime remains installed. If it fails to start, Aileron will no longer be able to try this fallback."
        } else {
            "This removes the selected runtime image from local storage."
        })
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("remove", "Remove");
    dialog.set_response_appearance("remove", libadwaita::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");

    let list_box = list_box.clone();
    let image_id = image_id.to_string();
    dialog.connect_response(None, move |_, response| {
        if response == "remove" {
            remove_runtime_image(&list_box, &image_id, fallback);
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

fn format_bytes(bytes: i64) -> String {
    if bytes <= 0 {
        return "unknown size".to_string();
    }
    let bytes = bytes as f64;
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes;
    let mut unit = units[0];
    for next_unit in units.iter().skip(1) {
        if value < 1024.0 {
            break;
        }
        value /= 1024.0;
        unit = next_unit;
    }
    if unit == "B" {
        format!("{} {unit}", value as i64)
    } else {
        format!("{value:.1} {unit}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[hegel::test]
    fn formats_non_positive_runtime_image_sizes_as_unknown(tc: TestCase) {
        let bytes = tc.draw(gs::integers::<i64>().max_value(0));

        assert_eq!(format_bytes(bytes), "unknown size");
    }

    #[hegel::test]
    fn formats_runtime_image_sizes_with_expected_units(tc: TestCase) {
        let bytes = tc.draw(gs::integers::<i64>().min_value(1).max_value(i64::MAX / 2));
        let formatted = format_bytes(bytes);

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
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024 * 1024), "1.0 MB");
    }

    fn unchecked_image() -> OciRuntimeImage {
        OciRuntimeImage {
            image_id: "runtime".to_string(),
            removable_fallback: None,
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
                    installs: Vec::new(),
                    cache_bytes: None,
                }),
            );
        };
        refresh();
        let rows = &view.rows.list;
        let first_row = rows.row_at_index(0).unwrap();
        let second_row = rows.row_at_index(1).unwrap();
        refresh();
        assert_eq!(rows.row_at_index(0).unwrap(), first_row);
        assert_eq!(rows.row_at_index(1).unwrap(), second_row);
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
    fn runtime_status_label_hides_unchecked_update_wording() {
        assert_eq!(
            runtime_status_label(
                "installed: update not checked",
                "registry.example/runtime:cpu"
            ),
            "installed"
        );
        assert_eq!(
            runtime_status_label("not checkable", "localhost/runtime:cpu"),
            "not checkable"
        );
    }

    #[test]
    fn presents_digest_pinned_runtime() {
        let tagged = "ghcr.io/example/runtime:vulkan";
        let pinned = format!("{tagged}@sha256:{}", "0123456789abcdef".repeat(4));
        assert_eq!(runtime_ref_label(&pinned), "0123456789ab");
        assert_eq!(
            runtime_status_label("not checkable", &pinned),
            "digest pinned"
        );
        assert_eq!(
            runtime_status_label("system package", &pinned),
            "system package"
        );
        assert_eq!(runtime_ref_label(tagged), tagged);
    }
}
