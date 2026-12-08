pub(super) mod chat;
pub(super) mod embedding;
pub(super) mod overview;
pub(super) mod reasoning;
pub(super) mod speech;
pub(super) mod text;
pub(super) mod tool;
pub(super) mod vision;

use gtk4::prelude::*;
use gtk4::{Align, Box, Label, Orientation, ScrolledWindow, TextBuffer, TextView};

pub(super) fn scrollable_page<W: IsA<gtk4::Widget>>(child: &W) -> gtk4::Widget {
    ScrolledWindow::builder()
        .child(
            &libadwaita::Clamp::builder()
                .maximum_size(760)
                .tightening_threshold(620)
                .child(child)
                .build(),
        )
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .hexpand(true)
        .vexpand(true)
        .build()
        .upcast()
}

fn workspace(title: &str, description: &str) -> Box {
    let column = Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(12)
        .margin_top(20)
        .margin_bottom(24)
        .margin_start(20)
        .margin_end(20)
        .build();
    column.append(
        &Label::builder()
            .label(title)
            .xalign(0.0)
            .wrap(true)
            .css_classes(["title-1"])
            .build(),
    );
    column.append(
        &Label::builder()
            .label(description)
            .xalign(0.0)
            .wrap(true)
            .margin_bottom(8)
            .build(),
    );
    column
}

fn stack_columns(groups: &[&Box]) -> libadwaita::Breakpoint {
    let stacked = libadwaita::Breakpoint::new(
        libadwaita::BreakpointCondition::parse("max-width: 800sp").unwrap(),
    );
    for &columns in groups {
        stacked.add_setter(
            columns,
            "orientation",
            Some(&Orientation::Vertical.to_value()),
        );
        stacked.add_setter(columns, "homogeneous", Some(&false.to_value()));
    }
    stacked
}

fn responsive_workspace(workspace: &Box, stacked: libadwaita::Breakpoint) -> gtk4::Widget {
    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .child(
            &libadwaita::Clamp::builder()
                .maximum_size(1320)
                .tightening_threshold(1120)
                .child(workspace)
                .build(),
        )
        .build();
    use libadwaita::prelude::BreakpointBinExt;
    let layout = libadwaita::BreakpointBin::new();
    layout.set_size_request(300, 240);
    layout.add_breakpoint(stacked);
    layout.set_child(Some(&scroll));
    layout.upcast()
}

fn editor(
    label: &str,
    buffer: &TextBuffer,
    editable: bool,
    height: i32,
    stacked: Option<&libadwaita::Breakpoint>,
) -> Box {
    let view = TextView::builder()
        .buffer(buffer)
        .editable(editable)
        .build();
    text_panel(label, &view, height, stacked)
}

fn text_panel(
    label: &str,
    view: &TextView,
    height: i32,
    stacked: Option<&libadwaita::Breakpoint>,
) -> Box {
    let column = Box::new(Orientation::Vertical, 6);
    let heading = Label::builder()
        .label(label)
        .halign(Align::Start)
        .css_classes(["heading"])
        .build();
    view.set_wrap_mode(gtk4::WrapMode::WordChar);
    view.set_top_margin(12);
    view.set_bottom_margin(12);
    view.set_left_margin(14);
    view.set_right_margin(14);
    view.update_relation(&[gtk4::accessible::Relation::LabelledBy(&[
        heading.upcast_ref()
    ])]);
    column.append(&heading);
    let scroll = ScrolledWindow::builder()
        .css_classes(["card"])
        .overflow(gtk4::Overflow::Hidden)
        .child(view)
        .min_content_height(height)
        .build();
    if let Some(stacked) = stacked {
        scroll.set_vexpand(true);
        stacked.add_setter(&scroll, "vexpand", Some(&false.to_value()));
    }
    column.append(&scroll);
    column
}

fn result_panel(
    title: &str,
    buffer: &TextBuffer,
    height: i32,
    stacked: Option<&libadwaita::Breakpoint>,
) -> Box {
    let panel = editor(title, buffer, false, height, stacked);
    panel.set_visible(false);
    buffer.connect_changed(glib::clone!(
        #[weak]
        panel,
        move |buffer| {
            panel.set_visible(buffer.char_count() > 0);
        }
    ));
    panel
}
