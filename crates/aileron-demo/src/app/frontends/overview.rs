use gtk4::{Align, Box, Button, Image, Label, Orientation};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, PreferencesGroup};

pub(crate) fn build_page(compact: &libadwaita::Breakpoint) -> gtk4::Widget {
    let root = Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(24)
        .margin_top(20)
        .margin_bottom(30)
        .margin_start(20)
        .margin_end(20)
        .build();
    let introduction = Box::new(Orientation::Horizontal, 16);
    let windsock = illustration(
        include_bytes!("../../../data/io.github.razzeee.aileron.Demo.svg"),
        74,
    );
    introduction.append(&windsock);
    compact.add_setter(&windsock, "pixel-size", Some(&48.to_value()));
    let copy = Box::builder()
        .orientation(Orientation::Vertical)
        .spacing(4)
        .valign(Align::Center)
        .build();
    copy.append(
        &Label::builder()
            .label("Try a Local Model")
            .xalign(0.0)
            .wrap(true)
            .css_classes(["title-1"])
            .build(),
    );
    copy.append(
        &Label::builder()
            .label("Choose an experiment to run on this computer.")
            .xalign(0.0)
            .wrap(true)
            .build(),
    );
    introduction.append(&copy);
    root.append(&introduction);

    let inputs = PreferencesGroup::builder()
        .title("Start With an Input")
        .build();
    let shelf = Box::new(Orientation::Horizontal, 12);
    shelf.set_homogeneous(true);
    let rows = gtk4::ListBox::builder()
        .css_classes(["boxed-list"])
        .selection_mode(gtk4::SelectionMode::None)
        .visible(false)
        .build();
    compact.add_setter(&shelf, "visible", Some(&false.to_value()));
    compact.add_setter(&rows, "visible", Some(&true.to_value()));
    let styles = gtk4::CssProvider::new();
    styles.load_from_string(
        "
        .study-text { background: alpha(#55cbb8,.22); }
        .study-speech { background: alpha(#df8d79,.23); }
        .study-vision { background: alpha(#8eabe2,.26); }
        .study-tile { padding: 0; }
        .experiments row label.subtitle { opacity: max(80%, var(--dim-opacity)); }
    ",
    );
    gtk4::style_context_add_provider_for_display(
        &root.display(),
        &styles,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    for (tag, title, caption, art) in [
        (
            "text",
            "Text",
            "Summarize or rewrite a passage",
            include_bytes!("../../../data/text-study.svg").as_slice(),
        ),
        (
            "speech",
            "Audio",
            "Transcribe or translate a recording",
            include_bytes!("../../../data/audio-study.svg").as_slice(),
        ),
        (
            "vision",
            "Image",
            "Read text or find objects",
            include_bytes!("../../../data/image-study.svg").as_slice(),
        ),
    ] {
        let body = Box::new(Orientation::Vertical, 0);
        let image = illustration(art, 100);
        image.add_css_class(&format!("study-{tag}"));
        body.append(&image);
        let copy = Box::builder()
            .orientation(Orientation::Vertical)
            .spacing(4)
            .valign(Align::Center)
            .margin_top(10)
            .margin_bottom(14)
            .margin_start(14)
            .margin_end(14)
            .build();
        copy.append(
            &Label::builder()
                .label(title)
                .xalign(0.0)
                .css_classes(["title-3"])
                .build(),
        );
        copy.append(
            &Label::builder()
                .label(caption)
                .xalign(0.0)
                .wrap(true)
                .build(),
        );
        body.append(&copy);
        let button = Button::builder()
            .child(&body)
            .overflow(gtk4::Overflow::Hidden)
            .width_request(176)
            .hexpand(true)
            .css_classes(["card", "activatable", "study-tile"])
            .action_name("navigation.push")
            .action_target(&tag.to_variant())
            .build();
        shelf.append(&button);
        let row = ActionRow::builder()
            .title(title)
            .subtitle(caption)
            .activatable(true)
            .action_name("navigation.push")
            .action_target(&tag.to_variant())
            .build();
        row.add_prefix(&illustration(art, 40));
        row.add_suffix(&Image::from_icon_name("go-next-symbolic"));
        rows.append(&row);
    }
    inputs.add(&shelf);
    inputs.add(&rows);
    root.append(&inputs);

    let experiments = PreferencesGroup::builder()
        .title("More Experiments")
        .css_classes(["experiments"])
        .build();
    for (tag, title, subtitle, icon) in [
        (
            "chat",
            "Conversation",
            "Ask a question, then try a follow-up",
            "user-available-symbolic",
        ),
        (
            "reasoning",
            "Reasoning",
            "Compare the model’s reasoning with its answer",
            "dialog-question-symbolic",
        ),
        (
            "tools",
            "Tool Calls",
            "Review a tool request and decide whether to run it",
            "applications-system-symbolic",
        ),
        (
            "embed",
            "Embeddings",
            "See how a model represents text as numbers",
            "view-grid-symbolic",
        ),
    ] {
        let row = ActionRow::builder()
            .title(title)
            .subtitle(subtitle)
            .activatable(true)
            .action_name("navigation.push")
            .action_target(&tag.to_variant())
            .build();
        row.add_prefix(&Image::from_icon_name(icon));
        row.add_suffix(&Image::from_icon_name("go-next-symbolic"));
        experiments.add(&row);
    }
    root.append(&experiments);
    super::scrollable_page(&root)
}

fn illustration(svg: &'static [u8], size: i32) -> Image {
    let image = Image::from_gicon(&gio::BytesIcon::new(&glib::Bytes::from_static(svg)));
    image.set_pixel_size(size);
    image
}
