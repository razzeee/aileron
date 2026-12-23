use super::{
    ModelLists, RefreshGeneration, confirm_model_update, refresh_model_list, show_message,
};
use crate::pages::{active_installs::ActiveInstalls, runtimes_page};
use aileron_varlink::aileron_Models::{
    OciRuntimeImage, ProfileInfo, VarlinkClient, VarlinkClientInterface,
};
use gtk4::{Box, Button, Orientation};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, PreferencesGroup, PreferencesPage, ViewStack};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq)]
enum Status {
    Available(String, i64),
    Current,
    Unavailable,
    Unchecked,
    Failed,
    Updating,
}

impl Status {
    fn label(&self) -> &'static str {
        match self {
            Self::Available(..) => "Update available",
            Self::Current => "Up to date",
            Self::Unavailable => "Updates unavailable",
            Self::Unchecked => "Not checked",
            Self::Failed => "Update check failed",
            Self::Updating => "Updating…",
        }
    }
}

type Checks = HashMap<(String, String), Status>;

pub(super) struct Updates {
    page: glib::WeakRef<PreferencesPage>,
    content: glib::WeakRef<Box>,
    check: glib::WeakRef<Button>,
    checks: RefCell<Checks>,
    pub(super) installing: RefCell<HashSet<String>>,
    checking: Cell<bool>,
    refresh_queued: Cell<bool>,
    generation: RefreshGeneration,
}

impl Updates {
    pub(super) fn new(page: &PreferencesPage) -> Rc<Self> {
        let group = PreferencesGroup::new();
        let check = Button::with_label("Check for Updates");
        check.add_css_class("pill");
        check.set_halign(gtk4::Align::Center);
        group.add(&check);
        group.set_description(Some("Check the model catalog, Hugging Face and runtime registries for new versions. Choose which updates to download."));
        page.add(&group);
        let content = Box::new(Orientation::Vertical, 24);
        let results = PreferencesGroup::new();
        results.add(&content);
        page.add(&results);
        Rc::new(Self {
            page: page.downgrade(),
            content: content.downgrade(),
            check: check.downgrade(),
            checks: RefCell::default(),
            installing: RefCell::default(),
            checking: Cell::new(false),
            refresh_queued: Cell::new(false),
            generation: RefreshGeneration::default(),
        })
    }
}

pub(super) fn setup(page: &PreferencesPage, lists: &ModelLists) {
    let check = lists.updates.check.upgrade().unwrap();
    let buttons = lists.clone();
    check.connect_clicked(move |_| refresh(&buttons, true));
    let mapped = lists.clone();
    page.connect_map(move |_| refresh(&mapped, false));
    let initial = lists.clone();
    glib::idle_add_local_once(move || refresh(&initial, false));
    let runtime_changes = lists.clone();
    page.connect_root_notify(move |page| {
        if let Some(window) = page.root().and_downcast::<gtk4::ApplicationWindow>() {
            let refresh_action = gio::SimpleAction::new("refresh-updates", None);
            let lists = runtime_changes.clone();
            refresh_action.connect_activate(move |_, _| refresh(&lists, false));
            window.add_action(&refresh_action);
        }
    });
}

pub(super) fn install_started(lists: &ModelLists, id: &str) {
    lists.updates.installing.borrow_mut().insert(id.into());
    refresh(lists, false);
}

fn checked(result: Option<(Option<String>, i64)>) -> Status {
    match result {
        Some((Some(revision), size)) => Status::Available(revision, size),
        Some((None, _)) => Status::Current,
        None => Status::Failed,
    }
}

pub(super) fn record_check(
    lists: &ModelLists,
    id: &str,
    installed: &str,
    result: Option<(Option<String>, i64)>,
) {
    lists
        .updates
        .checks
        .borrow_mut()
        .insert((id.into(), installed.into()), checked(result));
    refresh(lists, false);
}

fn model_status(profile: &ProfileInfo, checks: &Checks) -> Status {
    if profile.can_check_updates != Some(true) && profile.can_recover_source != Some(true) {
        return Status::Unavailable;
    }
    checks
        .get(&(profile.profile_id.clone(), profile.installed_at.clone()))
        .cloned()
        .unwrap_or(Status::Unchecked)
}

fn runtime_status(image: &OciRuntimeImage) -> &'static str {
    if image.source == "system" {
        return "Updates unavailable (system package)";
    }
    if image.update_available {
        return "Update available";
    }
    match image.update_status.as_str() {
        "checking for updates" => "Checking for updates…",
        "updating" => "Updating…",
        "up to date" => "Up to date",
        "update check failed" => "Update check failed",
        "not checkable" if image.image_ref.contains("@sha256:") => {
            "Updates unavailable (digest pinned)"
        }
        "not checkable" | "installed: digest unavailable" => "Updates unavailable",
        _ => "Not checked",
    }
}

struct Inventory {
    profiles: Vec<ProfileInfo>,
    images: Vec<OciRuntimeImage>,
    installs: ActiveInstalls,
    results: Checks,
}

fn load(manual: bool) -> Result<Inventory, String> {
    let conn = aileron_ipc::client::connect().map_err(|e| e.to_string())?;
    let mut client = VarlinkClient::new(conn);
    if manual {
        client
            .refresh_runtime_updates()
            .call()
            .map_err(|e| e.to_string())?;
    }
    let mut profiles = client.list().call().map_err(|e| e.to_string())?.profiles;
    let mut results = Checks::new();
    if manual {
        for profile in &profiles {
            let id = profile.profile_id.clone();
            let status = if profile.can_check_updates == Some(true) {
                checked(
                    client
                        .check_model_update(id.clone())
                        .call()
                        .ok()
                        .map(|r| (r.revision, r.size_bytes)),
                )
            } else if profile.can_recover_source == Some(true) {
                match client.recover_model_source(id.clone()).call() {
                    Ok(r) if r.recovered => Status::Current,
                    Ok(_) => Status::Unavailable,
                    Err(_) => Status::Failed,
                }
            } else {
                continue;
            };
            results.insert((id, profile.installed_at.clone()), status);
        }
        profiles = client.list().call().map_err(|e| e.to_string())?.profiles;
    }
    let mut images = client
        .list_runtime_images()
        .call()
        .map_err(|e| e.to_string())?
        .images;
    let installs = ActiveInstalls::new(
        client
            .list_installs()
            .call()
            .map_err(|e| e.to_string())?
            .installs,
    );
    let downloads = installs.runtime_downloads();
    for image in &mut images {
        if downloads.contains_key(image.image_ref.as_str()) {
            image.update_status = "updating".into();
            image.update_available = false;
        }
    }
    profiles.sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
    Ok(Inventory {
        profiles,
        images,
        installs,
        results,
    })
}

pub(super) fn refresh(lists: &ModelLists, manual: bool) {
    let state = &lists.updates;
    if state.checking.get() {
        state.refresh_queued.set(true);
        return;
    }
    let Some(check) = state.check.upgrade() else {
        return;
    };
    if manual {
        state.checking.set(true);
        check.set_sensitive(false);
        check.set_label("Checking for Updates…");
        if let Some(content) = state.content.upgrade() {
            content.set_sensitive(false);
        }
    }
    let generation = state.generation.begin();
    let lists = lists.clone();
    glib::spawn_future_local(async move {
        let state = &lists.updates;
        let mut result = gio::spawn_blocking(move || load(manual)).await;
        if !state.generation.is_current(generation) {
            return;
        }
        state.checking.set(false);
        check.set_sensitive(true);
        check.set_label("Check for Updates");
        let (Some(content), Some(page)) = (state.content.upgrade(), state.page.upgrade()) else {
            return;
        };
        content.set_sensitive(true);
        if manual && let Ok(Ok(inventory)) = &mut result {
            *state.checks.borrow_mut() = std::mem::take(&mut inventory.results);
            if lists.profiles.is_mapped() {
                refresh_model_list(&lists);
            }
        }
        if state.refresh_queued.replace(false) {
            refresh(&lists, false);
            return;
        }
        while let Some(child) = content.first_child() {
            content.remove(&child);
        }
        let badge = page
            .ancestor(ViewStack::static_type())
            .and_downcast::<ViewStack>()
            .map(|stack| stack.page(&page));
        let Ok(Ok(inventory)) = result else {
            let error = gtk4::Label::new(Some(
                "Could not load updates. Check that Aileron is running and try again.",
            ));
            error.set_wrap(true);
            content.append(&error);
            if let Some(badge) = badge {
                badge.set_badge_number(0);
            }
            return;
        };
        let pending = inventory
            .profiles
            .iter()
            .any(|p| inventory.installs.contains(&p.profile_id))
            || inventory.images.iter().any(|i| {
                matches!(
                    i.update_status.as_str(),
                    "checking for updates" | "updating"
                )
            });
        let count = render(
            &content,
            &lists,
            inventory.profiles,
            inventory.images,
            &inventory.installs,
        );
        if let Some(badge) = badge {
            badge.set_badge_number(count);
        }
        if pending {
            glib::timeout_add_local_once(std::time::Duration::from_secs(2), move || {
                if lists.updates.generation.is_current(generation) {
                    refresh(&lists, false);
                }
            });
        }
    });
}

fn render(
    content: &Box,
    lists: &ModelLists,
    profiles: Vec<ProfileInfo>,
    images: Vec<OciRuntimeImage>,
    installs: &ActiveInstalls,
) -> u32 {
    let available = PreferencesGroup::builder()
        .title("Available Updates")
        .build();
    let models = PreferencesGroup::builder().title("Models").build();
    let runtimes = PreferencesGroup::builder().title("Runtime Images").build();
    let mut count = 0;
    let mut other_models = false;
    let mut other_images = false;
    for profile in profiles {
        let status = if installs.contains(&profile.profile_id)
            || lists
                .updates
                .installing
                .borrow()
                .contains(&profile.profile_id)
        {
            Status::Updating
        } else {
            model_status(&profile, &lists.updates.checks.borrow())
        };
        let row = ActionRow::builder()
            .use_markup(false)
            .title(&profile.profile_id)
            .subtitle(match status {
                Status::Unavailable if profile.source == "system" => {
                    "Updates unavailable (system package)"
                }
                Status::Unavailable if profile.can_recover_source == Some(true) => {
                    "Updates unavailable. Could not verify the model source."
                }
                _ => status.label(),
            })
            .build();
        if let Status::Available(revision, size) = status {
            count += 1;
            row.set_subtitle(&format!(
                "Model files: {}",
                crate::pages::installed_size(size)
            ));
            let update = update_button(&row);
            let lists = lists.clone();
            update.connect_clicked(move |btn| {
                if let Some(window) = btn.root().and_downcast::<gtk4::Window>() {
                    confirm_model_update(
                        profile.profile_id.clone(),
                        revision.clone(),
                        size,
                        lists.clone(),
                        window,
                    );
                }
            });
            available.add(&row);
        } else {
            other_models = true;
            models.add(&row);
        }
    }
    for image in images {
        let row = ActionRow::builder()
            .use_markup(false)
            .title(runtimes_page::image_title(&image))
            .subtitle(runtime_status(&image))
            .build();
        if image.source != "system" && image.update_available {
            count += 1;
            row.set_subtitle("Runtime image");
            let update = update_button(&row);
            let lists = lists.clone();
            update.connect_clicked(move |btn| {
                let btn = btn.clone();
                btn.set_sensitive(false);
                btn.set_label("Updating…");
                let window = btn.root().and_downcast::<gtk4::Window>();
                let lists = lists.clone();
                let image_ref = image.image_ref.clone();
                glib::spawn_future_local(async move {
                    if let Err(reason) = runtimes_page::update_image(image_ref).await {
                        show_message(
                            window.as_ref(),
                            "Could not start runtime update",
                            &format!("Check that Aileron is running, then check for updates again.\n\n{reason}"),
                        );
                    }
                    refresh(&lists, false);
                    (lists.models_changed)();
                });
            });
            available.add(&row);
        } else {
            other_images = true;
            runtimes.add(&row);
        }
    }
    if count > 0 {
        content.append(&available);
    }
    if other_models {
        content.append(&models);
    }
    if other_images {
        content.append(&runtimes);
    }
    if content.first_child().is_none() {
        content.append(&gtk4::Label::new(Some(
            "No models or runtime images installed.",
        )));
    }
    count
}

fn update_button(row: &ActionRow) -> Button {
    let button = Button::with_label("Update");
    button.set_valign(gtk4::Align::Center);
    row.add_suffix(&button);
    button
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_results_belong_to_one_installation() {
        let mut profile = super::super::tests::installed_profile("example");
        let mut results = Checks::new();
        assert_eq!(model_status(&profile, &results), Status::Unavailable);
        profile.can_recover_source = Some(true);
        assert_eq!(model_status(&profile, &results), Status::Unchecked);
        profile.can_check_updates = Some(true);
        let key = (profile.profile_id.clone(), profile.installed_at.clone());
        results.insert(key.clone(), checked(None));
        assert_eq!(model_status(&profile, &results), Status::Failed);
        results.insert(key.clone(), checked(Some((None, 0))));
        assert_eq!(model_status(&profile, &results), Status::Current);
        results.insert(key, checked(Some((Some("revision".into()), 123))));
        assert_eq!(
            model_status(&profile, &results),
            Status::Available("revision".into(), 123)
        );
        profile.installed_at = "later".into();
        assert_eq!(model_status(&profile, &results), Status::Unchecked);
    }
}
