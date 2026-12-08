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

fn editor(label: &str, buffer: &TextBuffer, editable: bool, height: i32) -> Box {
    let column = Box::new(Orientation::Vertical, 6);
    let heading = Label::builder()
        .label(label)
        .halign(Align::Start)
        .css_classes(["heading"])
        .build();
    let view = TextView::builder()
        .buffer(buffer)
        .editable(editable)
        .wrap_mode(gtk4::WrapMode::WordChar)
        .top_margin(12)
        .bottom_margin(12)
        .left_margin(14)
        .right_margin(14)
        .build();
    view.update_relation(&[gtk4::accessible::Relation::LabelledBy(&[
        heading.upcast_ref()
    ])]);
    column.append(&heading);
    column.append(
        &ScrolledWindow::builder()
            .css_classes(["card"])
            .overflow(gtk4::Overflow::Hidden)
            .child(&view)
            .min_content_height(height)
            .build(),
    );
    column
}

fn result_panel(title: &str, buffer: &TextBuffer, height: i32) -> Box {
    let panel = editor(title, buffer, false, height);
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
