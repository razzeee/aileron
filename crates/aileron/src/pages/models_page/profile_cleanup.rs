use super::{ModelLists, RefreshGeneration, refresh_model_page, show_message};
use aileron_varlink::aileron_Models::{VarlinkClient, VarlinkClientInterface};
use gtk4::{Box, CheckButton, Label, Orientation, ScrolledWindow};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, AlertDialog, PreferencesGroup};
use std::cell::RefCell;
use std::rc::Rc;

async fn preview(ids: Vec<String>) -> Result<(Vec<String>, i64), String> {
    gio::spawn_blocking(move || {
        let conn = aileron_ipc::client::connect().map_err(|e| e.to_string())?;
        VarlinkClient::new(conn)
            .preview_profile_removal(ids)
            .call()
            .map(|r| (r.eligible, r.reclaimable_bytes))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Could not check model files.".to_owned())?
}

pub(super) fn open(row: &ActionRow, lists: ModelLists) {
    let row = row.clone();
    let window = row.root().and_downcast::<gtk4::Window>();
    row.set_sensitive(false);
    glib::spawn_future_local(async move {
        let result = preview(Vec::new()).await;
        row.set_sensitive(true);
        match result {
            Ok((ids, _)) if ids.is_empty() => show_message(
                window.as_ref(),
                "No profiles to remove",
                "Aileron keeps profiles assigned to tasks, in use, updating or managed by the system.",
            ),
            Ok((ids, _)) => choose(ids, lists, window),
            Err(error) => show_message(window.as_ref(), "Could not check profiles", &error),
        }
    });
}

fn choose(ids: Vec<String>, lists: ModelLists, window: Option<gtk4::Window>) {
    let dialog = AlertDialog::builder()
        .heading("Remove unassigned profiles?")
        .body("Select profiles to delete. Aileron keeps model files that other profiles still use.")
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("remove", "Remove");
    dialog.set_response_appearance("remove", libadwaita::ResponseAppearance::Destructive);
    dialog.set_response_enabled("remove", false);
    dialog.set_close_response("cancel");

    let content = Box::new(Orientation::Vertical, 12);
    let group = PreferencesGroup::new();
    let scroll = ScrolledWindow::builder()
        .child(&group)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .max_content_height(260)
        .propagate_natural_height(true)
        .build();
    content.append(&scroll);
    let summary = Label::new(None);
    summary.set_wrap(true);
    summary.add_css_class("numeric");
    content.append(&summary);
    dialog.set_extra_child(Some(&content));
    let selected = Rc::new(RefCell::new(Vec::<String>::new()));
    let generation = RefreshGeneration::default();
    for id in ids {
        let row = ActionRow::builder().use_markup(false).title(&id).build();
        let check = CheckButton::new();
        row.add_prefix(&check);
        row.set_activatable_widget(Some(&check));
        group.add(&row);
        let selected = selected.clone();
        let summary = summary.clone();
        let generation = generation.clone();
        let weak = dialog.downgrade();
        check.connect_toggled(move |check| {
            let Some(dialog) = weak.upgrade() else { return };
            let mut ids = selected.borrow_mut();
            if check.is_active() {
                ids.push(id.clone());
            } else {
                ids.retain(|i| i != &id);
            }
            let current = generation.begin();
            dialog.set_response_enabled("remove", false);
            if ids.is_empty() {
                summary.set_label("");
                return;
            }
            summary.set_label("Calculating space…");
            let ids = ids.clone();
            let summary = summary.clone();
            let generation = generation.clone();
            glib::spawn_future_local(async move {
                let result = preview(ids.clone()).await;
                if !generation.is_current(current) { return; }
                match result {
                    Ok((eligible, bytes)) if ids.iter().all(|id| eligible.contains(id)) => {
                        summary.set_label(&format!("Estimated space freed: {}", glib::format_size(bytes as u64)));
                        dialog.set_response_enabled("remove", true);
                    }
                    Ok(_) => summary.set_label("A selected profile is no longer available. Reopen this dialog to refresh the list."),
                    Err(_) => summary.set_label("Could not check model files. Try selecting the profiles again."),
                }
            });
        });
    }
    let parent = window.clone();
    dialog.connect_response(Some("remove"), move |_, _| {
        let ids = selected.take();
        let lists = lists.clone();
        let parent = parent.clone();
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || remove(ids)).await;
            refresh_model_page(&lists);
            match result {
                Ok(Ok(())) => (),
                Ok(Err(message)) => {
                    show_message(parent.as_ref(), "Profile cleanup incomplete", &message)
                }
                Err(_) => show_message(
                    parent.as_ref(),
                    "Profile cleanup interrupted",
                    "Check the installed profiles before trying again.",
                ),
            }
        });
    });
    dialog.present(window.as_ref());
}

fn remove(ids: Vec<String>) -> Result<(), String> {
    let conn = aileron_ipc::client::connect().map_err(|e| e.to_string())?;
    let mut client = VarlinkClient::new(conn);
    let mut errors = Vec::new();
    for id in ids {
        match client.delete_profile(id.clone(), false).call() {
            Ok(reply) if reply.cleanup_error.is_some() => errors.push(format!("{id}: Profile removed. Choose \"Remove Unused Model Files…\" to retry file cleanup.")),
            Ok(_) => (),
            Err(e) if e.to_string().contains("ProfileInUse") => errors.push(format!("{id}: This profile is now in use.")),
            Err(e) => errors.push(format!("{id}: {e}")),
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}
