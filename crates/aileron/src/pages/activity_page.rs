use gtk4::prelude::*;
use gtk4::{Button, ListBox};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, AlertDialog, PreferencesGroup, PreferencesPage};
use relm4::{ComponentParts, ComponentSender, SimpleComponent};

pub struct ActivityPage;

#[derive(Debug)]
pub enum ActivityMsg {
    Refresh,
}

pub struct ActivityWidgets {
    rows: super::LiveList<ActionRow>,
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
    group.set_title("Active sessions");
    group.set_description(Some("See which apps are using models right now."));

    let list_box = ListBox::new();
    list_box.set_selection_mode(gtk4::SelectionMode::None);
    list_box.add_css_class("boxed-list");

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

fn refresh_sessions(rows: &super::LiveList<ActionRow>, sender: ComponentSender<ActivityPage>) {
    use aileron_varlink::aileron_Sessions::{VarlinkClient, VarlinkClientInterface};
    let sessions = aileron_ipc::client::connect()
        .map_err(|_| "Start aileron-daemon, then refresh this page.")
        .and_then(|conn| {
            VarlinkClient::new(conn)
                .list_active()
                .call()
                .map_err(|_| "Could not read the active sessions.")
        });
    let mut items = Vec::new();
    match sessions {
        Err(reason) => items.push((
            "error".into(),
            ("Sessions unavailable".into(), reason.into(), None),
        )),
        Ok(reply) if reply.sessions.is_empty() => items.push((
            "empty".into(),
            (
                "No active sessions".into(),
                "Sessions appear here when an app asks to use a model.".into(),
                None,
            ),
        )),
        Ok(mut reply) => {
            reply.sessions.sort_by(|a, b| {
                (&a.started_at, &a.session_id).cmp(&(&b.started_at, &b.session_id))
            });
            for session in reply.sessions {
                items.push((
                    format!("session:{}", session.session_id),
                    (
                        format!("{} — {}", session.app_id, session.use_case),
                        format!("started: {}", session.started_at),
                        Some(session.session_id),
                    ),
                ));
            }
        }
    }
    rows.refresh(
        items,
        |(_, _, id)| {
            let row = ActionRow::new();
            if let Some(id) = id.clone() {
                let button = Button::with_label("End Session");
                button.set_valign(gtk4::Align::Center);
                let sender = sender.clone();
                button.connect_clicked(move |btn| {
                    confirm_kill_session(
                        &id,
                        sender.clone(),
                        btn.root().and_downcast::<gtk4::Window>().as_ref(),
                    )
                });
                row.add_suffix(&button);
            }
            (row.clone().upcast(), row)
        },
        |row, (title, subtitle, _)| {
            row.set_title(title);
            row.set_subtitle(subtitle);
        },
    );
}

fn confirm_kill_session(
    session_id: &str,
    sender: ComponentSender<ActivityPage>,
    window: Option<&gtk4::Window>,
) {
    let dialog = AlertDialog::builder()
        .heading("End Session?")
        .body("This immediately stops the selected app session.")
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("kill", "End Session");
    dialog.set_response_appearance("kill", libadwaita::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");

    let session_id = session_id.to_string();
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
        }
        sender.input(ActivityMsg::Refresh);
    });
    dialog.present(window);
}
