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
        let breakpoint = Breakpoint::new(BreakpointCondition::parse("max-width: 680sp").unwrap());
        let downloads = downloads_page::DownloadsPage::builder()
            .launch((window.clone(), breakpoint.clone()))
            .detach();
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
        runtimes
            .widget()
            .connect_map(move |_| runtimes_sender.emit(runtimes_page::RuntimesMsg::Refresh));
        build_window(&window, &stack, &downloads, &breakpoint);
        let overview_sender = overview.sender().clone();
        let permissions_sender = permissions.sender().clone();
        window.connect_is_active_notify(move |window| {
            if !window.is_active() || !stack.is_mapped() {
                return;
            }
            match stack.visible_child_name().as_deref() {
                Some("overview") => overview_sender.emit(overview_page::OverviewMsg::Refresh),
                Some("permissions") => {
                    permissions_sender.emit(permissions_page::PermissionsMsg::Refresh)
                }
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

fn build_window(
    window: &ApplicationWindow,
    stack: &ViewStack,
    downloads: &Controller<downloads_page::DownloadsPage>,
    breakpoint: &Breakpoint,
) {
    let sidebar = ViewSwitcherSidebar::builder().stack(stack).build();
    let sidebar_view = ToolbarView::new();
    let sidebar_header = HeaderBar::new();
    sidebar_view.add_top_bar(&sidebar_header);
    let navigation = gtk4::Stack::new();
    navigation.add_named(&sidebar, Some("full"));
    navigation.set_hhomogeneous(false);
    let rail = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    rail.set_margin_start(4);
    rail.set_margin_end(4);
    for page in stack.pages().iter::<libadwaita::ViewStackPage>().flatten() {
        let name = page.name().unwrap();
        let button = gtk4::ToggleButton::builder()
            .icon_name(page.icon_name().unwrap())
            .tooltip_text(page.title().unwrap())
            .action_name("win.visit")
            .action_target(&name.to_variant())
            .css_classes(["flat"])
            .build();
        stack
            .bind_property("visible-child-name", &button, "active")
            .transform_to(move |_, current: String| Some(current == name))
            .sync_create()
            .build();
        rail.append(&button);
    }
    let scroll = gtk4::ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .child(&rail)
        .build();
    navigation.add_named(&scroll, Some("compact"));
    sidebar_view.set_content(Some(&navigation));
    sidebar_view.add_bottom_bar(downloads.widget());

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
    breakpoint.add_setter(
        &navigation,
        "visible-child-name",
        Some(&"compact".to_value()),
    );
    breakpoint.add_setter(&sidebar_header, "visible", Some(&false.to_value()));
    breakpoint.add_setter(&split, "min-sidebar-width", Some(&52.0.to_value()));
    breakpoint.add_setter(&split, "max-sidebar-width", Some(&52.0.to_value()));
    window.add_breakpoint(breakpoint.clone());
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
    let downloads_sender = downloads.sender().clone();
    visit.connect_activate(glib::clone!(
        #[weak]
        split,
        #[weak]
        stack,
        move |_, target| {
            if let Some(name) = target.and_then(|v| v.str()) {
                if name == "downloads" {
                    downloads_sender.emit(downloads_page::DownloadsMsg::Open);
                    return;
                }
                stack.set_visible_child_name(name);
                split.set_show_content(true);
            }
        }
    ));
    window.add_action(&visit);
}
