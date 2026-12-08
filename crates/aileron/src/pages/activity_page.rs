use aileron_varlink::aileron_Sessions::SessionInfo;
use gtk4::ListBox;
use gtk4::prelude::*;
use libadwaita::prelude::*;
use libadwaita::{ActionRow, AlertDialog, PreferencesGroup, PreferencesPage};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};

pub struct ActivityPage;

#[derive(Debug)]
pub enum ActivityMsg {
    Refresh,
}

pub struct ActivityWidgets {
    rows: super::LiveList<()>,
}

impl SimpleComponent for ActivityPage {
    type Init = ();
    type Input = ActivityMsg;
    type Output = ();
    type Widgets = ActivityWidgets;
    type Root = PreferencesPage;

    fn init_root() -> Self::Root {
        PreferencesPage::new()
    }

    fn init(
        (): Self::Init,
        page: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let list_box = build_page(&page, sender.clone());
        let rows = super::LiveList::new(&list_box);
        list_box.connect_map(move |_| sender.input(ActivityMsg::Refresh));
        ComponentParts {
            model: ActivityPage,
            widgets: ActivityWidgets { rows },
        }
    }

    fn update(&mut self, msg: Self::Input, _sender: ComponentSender<Self>) {
        match msg {
            ActivityMsg::Refresh => {}
        }
    }

    fn update_view(&self, widgets: &mut Self::Widgets, sender: ComponentSender<Self>) {
        if widgets.rows.list.is_mapped() {
            refresh_sessions(&widgets.rows, sender);
        }
    }
}

fn build_page(page: &PreferencesPage, sender: ComponentSender<ActivityPage>) -> ListBox {
    let group = PreferencesGroup::new();
    group.set_title("Open Sessions");
    group.set_description(Some("Select a session to see its profile or stop it."));

    let list_box = ListBox::new();
    list_box.set_selection_mode(gtk4::SelectionMode::None);
    list_box.add_css_class("boxed-list");
    list_box.set_placeholder(Some(
        &libadwaita::StatusPage::builder()
            .icon_name("system-run-symbolic")
            .title("No Active Sessions")
            .description("Sessions appear here when an app asks to use a model.")
            .css_classes(["compact"])
            .build(),
    ));

    group.add(&list_box);

    {
        glib::timeout_add_seconds_local(2, move || {
            sender.input(ActivityMsg::Refresh);
            glib::ControlFlow::Continue
        });
    }

    page.add(&group);
    list_box
}

fn refresh_sessions(rows: &super::LiveList<()>, sender: ComponentSender<ActivityPage>) {
    use aileron_varlink::aileron_Sessions::{VarlinkClient, VarlinkClientInterface};
    let sessions = aileron_ipc::client::connect()
        .map_err(|_| "Start aileron-daemon. The list refreshes automatically.")
        .and_then(|conn| {
            VarlinkClient::new(conn)
                .list_active()
                .call()
                .map_err(|_| "Could not read the active sessions.")
        });
    match sessions {
        Err(reason) => rows.refresh(
            vec![(format!("error:{reason}"), reason)],
            |reason| {
                let row = ActionRow::builder()
                    .title("Sessions Unavailable")
                    .subtitle(*reason)
                    .build();
                (row.upcast(), ())
            },
            |_, _| {},
        ),
        Ok(mut reply) => {
            reply.sessions.sort_by(|a, b| {
                (&a.started_at, &a.session_id).cmp(&(&b.started_at, &b.session_id))
            });
            rows.refresh(
                reply
                    .sessions
                    .into_iter()
                    .map(|session| (session.session_id.clone(), session))
                    .collect(),
                |session| (session_row(session, sender.clone()).upcast(), ()),
                |_, _| {},
            );
        }
    }
}

fn session_row(
    session: &SessionInfo,
    sender: ComponentSender<ActivityPage>,
) -> libadwaita::ExpanderRow {
    let task = super::models_page::task_name(&session.use_case);
    let row = libadwaita::ExpanderRow::builder()
        .use_markup(false)
        .title(task)
        .subtitle(&session.app_id)
        .build();
    for (title, value) in [
        ("Profile", session.profile_id.clone()),
        (
            "Started",
            super::permissions_page::format_local_time(&session.started_at),
        ),
    ] {
        row.add_row(
            &ActionRow::builder()
                .use_markup(false)
                .title(title)
                .subtitle(value)
                .build(),
        );
    }
    let end = libadwaita::ButtonRow::builder()
        .title("End Session…")
        .build();
    end.add_css_class("destructive-action");
    let id = session.session_id.clone();
    let message = format!("Stop the task \"{task}\" for {}?", session.app_id);
    end.connect_activated(move |button| {
        confirm_kill_session(
            &id,
            &message,
            sender.clone(),
            button.root().and_downcast::<gtk4::Window>().as_ref(),
        );
    });
    row.add_row(&end);
    row
}

fn confirm_kill_session(
    session_id: &str,
    message: &str,
    sender: ComponentSender<ActivityPage>,
    window: Option<&gtk4::Window>,
) {
    let dialog = AlertDialog::builder()
        .heading("End Session?")
        .body(message)
        .body_use_markup(false)
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("kill", "End Session");
    dialog.set_response_appearance("kill", libadwaita::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");

    let session_id = session_id.to_string();
    let parent = window.cloned();
    dialog.connect_response(None, move |_, response| {
        if response != "kill" {
            return;
        }
        use aileron_varlink::aileron_Sessions::VarlinkClientInterface;
        let result = aileron_ipc::client::connect()
            .map_err(|error| error.to_string())
            .and_then(|conn| {
                let mut c = aileron_varlink::aileron_Sessions::VarlinkClient::new(conn);
                c.kill_session(session_id.clone())
                    .call()
                    .map_err(|error| error.to_string())
            });
        if let Err(reason) = result {
            tracing::error!(%session_id, %reason, "failed to kill session");
            let error = AlertDialog::builder()
                .heading("Could Not End Session")
                .body(&reason)
                .body_use_markup(false)
                .build();
            error.add_response("close", "Close");
            error.set_close_response("close");
            error.present(parent.as_ref());
        }
        sender.input(ActivityMsg::Refresh);
    });
    dialog.present(window);
}
