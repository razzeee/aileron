use libadwaita::prelude::*;
use libadwaita::{
    ApplicationWindow, Breakpoint, BreakpointCondition, HeaderBar, NavigationPage,
    NavigationSplitView, ToolbarView, ViewStack, ViewSwitcherSidebar,
};
use relm4::{
    Component, ComponentController, ComponentParts, ComponentSender, Controller, RelmApp,
    SimpleComponent,
};

use crate::pages::{
    activity_page, downloads_page, models_page, overview_page, permissions_page, runtimes_page,
};

#[derive(Debug)]
pub enum AppMsg {}

pub struct AppModel {
    _overview: Controller<overview_page::OverviewPage>,
    _runtimes: Controller<runtimes_page::RuntimesPage>,
    _permissions: Controller<permissions_page::PermissionsPage>,
    _downloads: Controller<downloads_page::DownloadsPage>,
    _activity: Controller<activity_page::ActivityPage>,
}

pub struct AppWidgets;

pub fn run() {
    libadwaita::init().expect("failed to initialise libadwaita");
    let app = RelmApp::new(crate::APP_ID);
    app.run::<AppModel>(());
}

impl SimpleComponent for AppModel {
    type Init = ();
    type Input = AppMsg;
    type Output = ();
    type Widgets = AppWidgets;
    type Root = ApplicationWindow;

    fn init_root() -> Self::Root {
        ApplicationWindow::builder()
            .title("Aileron")
            .default_width(900)
            .default_height(680)
            .width_request(360)
            .height_request(294)
            .build()
    }

    fn init(
        (): Self::Init,
        window: Self::Root,
        _sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let overview = overview_page::OverviewPage::builder().launch(()).detach();
        let runtimes = runtimes_page::RuntimesPage::builder().launch(()).detach();
        let runtimes_sender = runtimes.sender().clone();
        let overview_sender = overview.sender().clone();
        let downloads = downloads_page::DownloadsPage::builder().launch(()).detach();
        let [tasks, library, installed] = models_page::build_pages(
            downloads.sender().clone(),
            std::rc::Rc::new(move || {
                let _ = runtimes_sender.send(runtimes_page::RuntimesMsg::Refresh);
                let _ = overview_sender.send(overview_page::OverviewMsg::Refresh);
            }),
        );
        let permissions = permissions_page::PermissionsPage::builder()
            .launch(())
            .detach();
        let activity = activity_page::ActivityPage::builder().launch(()).detach();

        let stack = ViewStack::new();
        for (child, name, title, icon, section) in [
            (
                overview.widget(),
                "overview",
                "Overview",
                "user-home-symbolic",
                None,
            ),
            (
                &tasks,
                "tasks",
                "Task Assignments",
                "view-list-symbolic",
                Some("Model Setup"),
            ),
            (
                &library,
                "library",
                "Profile Library",
                "folder-symbolic",
                None,
            ),
            (
                &installed,
                "installed",
                "Installed Profiles",
                "drive-harddisk-symbolic",
                None,
            ),
            (
                runtimes.widget(),
                "runtimes",
                "Runtimes",
                "applications-system-symbolic",
                None,
            ),
            (
                permissions.widget(),
                "permissions",
                "App Permissions",
                "system-lock-screen-symbolic",
                Some("Usage"),
            ),
            (
                downloads.widget(),
                "downloads",
                "Downloads",
                "folder-download-symbolic",
                None,
            ),
            (
                activity.widget(),
                "activity",
                "Active Sessions",
                "system-run-symbolic",
                None,
            ),
        ] {
            let page = stack.add_titled(child, Some(name), title);
            page.set_icon_name(Some(icon));
            if let Some(section) = section {
                page.set_starts_section(true);
                page.set_section_title(Some(section));
            }
        }
        let runtimes_sender = runtimes.sender().clone();
        let overview_sender = overview.sender().clone();
        stack.connect_visible_child_name_notify(move |stack| {
            match stack.visible_child_name().as_deref() {
                Some("overview") => {
                    let _ = overview_sender.send(overview_page::OverviewMsg::Refresh);
                }
                Some("runtimes") => {
                    let _ = runtimes_sender.send(runtimes_page::RuntimesMsg::Refresh);
                }
                _ => {}
            }
        });
        build_window(&window, &stack);
        let overview_sender = overview.sender().clone();
        let permissions_sender = permissions.sender().clone();
        let downloads_sender = downloads.sender().clone();
        window.connect_is_active_notify(move |window| {
            if !window.is_active() || !stack.is_mapped() {
                return;
            }
            match stack.visible_child_name().as_deref() {
                Some("overview") => overview_sender.emit(overview_page::OverviewMsg::Refresh),
                Some("permissions") => {
                    permissions_sender.emit(permissions_page::PermissionsMsg::Refresh)
                }
                Some("downloads") => downloads_sender.emit(downloads_page::DownloadsMsg::Refresh),
                _ => {}
            }
        });
        ComponentParts {
            model: AppModel {
                _overview: overview,
                _runtimes: runtimes,
                _permissions: permissions,
                _downloads: downloads,
                _activity: activity,
            },
            widgets: AppWidgets,
        }
    }

    fn update(&mut self, msg: Self::Input, _sender: ComponentSender<Self>) {
        match msg {}
    }
}

fn build_window(window: &ApplicationWindow, stack: &ViewStack) {
    let sidebar = ViewSwitcherSidebar::builder().stack(stack).build();
    let sidebar_view = ToolbarView::new();
    sidebar_view.add_top_bar(&HeaderBar::new());
    sidebar_view.set_content(Some(&sidebar));

    let toolbar_view = ToolbarView::new();
    toolbar_view.add_top_bar(&HeaderBar::new());
    toolbar_view.set_content(Some(stack));
    let content = NavigationPage::new(&toolbar_view, "Overview");
    let split = NavigationSplitView::builder()
        .min_sidebar_width(194.0)
        .max_sidebar_width(222.0)
        .sidebar(&NavigationPage::new(&sidebar_view, "Aileron"))
        .content(&content)
        .show_content(true)
        .build();
    let breakpoint = Breakpoint::new(BreakpointCondition::parse("max-width: 680sp").unwrap());
    breakpoint.add_setter(&split, "collapsed", Some(&true.to_value()));
    window.add_breakpoint(breakpoint);
    let overlay = libadwaita::ToastOverlay::new();
    overlay.set_child(Some(&split));
    window.set_content(Some(&overlay));

    stack.connect_visible_child_notify(glib::clone!(
        #[weak]
        content,
        move |stack| {
            if let Some(title) = stack
                .visible_child()
                .and_then(|child| stack.page(&child).title())
            {
                content.set_title(&title);
            }
        }
    ));
    sidebar.connect_activated(glib::clone!(
        #[weak]
        split,
        move |_| split.set_show_content(true)
    ));
    let visit = gio::SimpleAction::new("visit", Some(glib::VariantTy::STRING));
    visit.connect_activate(glib::clone!(
        #[weak]
        split,
        #[weak]
        stack,
        move |_, target| {
            if let Some(name) = target.and_then(|v| v.str()) {
                stack.set_visible_child_name(name);
                split.set_show_content(true);
            }
        }
    ));
    window.add_action(&visit);
}
