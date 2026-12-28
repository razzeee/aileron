use super::OperationQueue;
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;

use aileron_varlink::SUPPORTED_USE_CASES as USE_CASES;
use aileron_varlink::aileron_Models::{CatalogProfileInfo, ProfileInfo, UseCaseConflict};
use gtk4::prelude::*;
use gtk4::{Box, Button, CheckButton, DropDown, Label, ListBox, Orientation, SearchEntry};
use libadwaita::prelude::*;
use libadwaita::{ActionRow, AlertDialog, EntryRow, PreferencesGroup, PreferencesPage};

use super::downloads_page::DownloadsMsg;
use super::{RefreshGeneration, source_label};

mod profile_cleanup;
mod updates;

const LIBRARY_PAGE_SIZE: usize = 24;

pub fn build_pages(
    downloads: relm4::Sender<DownloadsMsg>,
    models_changed: Rc<dyn Fn()>,
) -> [PreferencesPage; 4] {
    let tasks_page = PreferencesPage::new();
    let library_page = PreferencesPage::new();
    let installed_page = PreferencesPage::new();

    let models_group = PreferencesGroup::new();
    let profile_groups = Box::new(Orientation::Vertical, 24);
    models_group.add(&profile_groups);
    let import_button = libadwaita::ButtonRow::builder()
        .title("Add From URL…")
        .start_icon_name("insert-link-symbolic")
        .build();

    let readiness_group = PreferencesGroup::new();
    let readiness_box = Box::new(Orientation::Vertical, 24);

    let library_group = PreferencesGroup::new();

    let library_box = ListBox::new();
    library_box.set_selection_mode(gtk4::SelectionMode::None);
    library_box.add_css_class("boxed-list");
    library_box.add_css_class("profile-library");
    let style = gtk4::CssProvider::new();
    style.load_from_string(
        ".profile-library row label.subtitle { opacity: max(80%, var(--dim-opacity)); }",
    );
    gtk4::style_context_add_provider_for_display(
        &library_box.display(),
        &style,
        gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let library_search = SearchEntry::new();
    library_search.set_placeholder_text(Some("Search profiles"));
    library_search.set_hexpand(true);
    library_search.update_property(&[gtk4::accessible::Property::Label("Search profiles")]);
    let shortcuts = gtk4::ShortcutController::new();
    shortcuts.set_scope(gtk4::ShortcutScope::Global);
    shortcuts.add_shortcut(gtk4::Shortcut::new(
        gtk4::ShortcutTrigger::parse_string("<Control>f"),
        Some(gtk4::CallbackAction::new(glib::clone!(
            #[weak]
            library_search,
            #[upgrade_or]
            glib::Propagation::Proceed,
            move |_, _| {
                library_search.grab_focus();
                glib::Propagation::Stop
            }
        ))),
    ));
    library_page.add_controller(shortcuts);

    let library_type =
        DropDown::from_strings(&["All types", "Text", "Vision", "Speech", "Runtime"]);
    library_type.set_tooltip_text(Some("Filter profiles by type"));
    library_type.update_property(&[gtk4::accessible::Property::Label("Profile type")]);

    let updates_page = PreferencesPage::new();
    let lists = ModelLists {
        updates: updates::Updates::new(&updates_page),
        downloads,
        profiles: profile_groups.clone(),
        readiness: readiness_box.clone(),
        readiness_refresh_generation: RefreshGeneration::default(),
        library: library_box.clone(),
        library_profiles: Rc::new(RefCell::new(None)),
        library_query: Rc::new(RefCell::new(String::new())),
        library_type_filter: Rc::new(Cell::new(LibraryTypeFilter::All)),
        library_limit: Rc::new(Cell::new(LIBRARY_PAGE_SIZE)),
        library_refresh_generation: RefreshGeneration::default(),
        assignments: OperationQueue::default(),
        models_changed,
    };

    {
        let lists = lists.clone();
        installed_page.connect_map(move |_| refresh_model_list(&lists));
    }
    {
        let lists = lists.clone();
        library_page.connect_map(move |_| refresh_library_list(&lists));
    }

    {
        let lists = lists.clone();
        import_button.connect_activated(move |btn| {
            let window = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
            show_url_install_dialog(window.as_ref(), lists.clone());
        });
    }

    {
        let lists = lists.clone();
        library_search.connect_search_changed(move |search| {
            *lists.library_query.borrow_mut() = search.text().to_string();
            lists.library_limit.set(LIBRARY_PAGE_SIZE);
            render_cached_library_list(&lists);
        });
    }

    {
        let lists = lists.clone();
        library_type.connect_selected_notify(move |dropdown| {
            lists
                .library_type_filter
                .set(LibraryTypeFilter::from_selected(dropdown.selected()));
            lists.library_limit.set(LIBRARY_PAGE_SIZE);
            render_cached_library_list(&lists);
        });
    }

    readiness_group.add(&readiness_box);
    tasks_page.add(&readiness_group);
    let search_group = PreferencesGroup::new();
    search_group.add(&library_search);
    library_page.add(&search_group);
    library_group.set_title("Profiles by Fit");
    library_group.set_header_suffix(Some(&library_type));
    library_group.add(&library_box);
    library_page.add(&library_group);
    installed_page.add(&models_group);
    let add = PreferencesGroup::builder().title("Add Profiles").build();
    let browse = ActionRow::builder()
        .title("Browse Profile Library")
        .activatable(true)
        .action_name("win.visit")
        .action_target(&"library".to_variant())
        .build();
    browse.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
    add.add(&browse);
    add.add(&import_button);
    installed_page.add(&add);
    let cleanup_group = PreferencesGroup::new();
    cleanup_group.set_title("Storage");
    let profiles = ActionRow::builder()
        .title("Remove Unassigned Profiles…")
        .subtitle("Choose which profiles to remove and see how much space you could free.")
        .activatable(true)
        .build();
    profiles.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
    profiles.connect_activated({
        let lists = lists.clone();
        move |row| profile_cleanup::open(row, lists.clone())
    });
    cleanup_group.add(&profiles);
    let cleanup = ActionRow::new();
    cleanup.set_title("Remove Unused Model Files…");
    cleanup.set_subtitle("Delete leftover files without removing any profiles.");
    cleanup.set_activatable(true);
    cleanup.add_suffix(&gtk4::Image::from_icon_name("edit-clear-all-symbolic"));
    cleanup.connect_activated(|button| {
        let window = button.root().and_downcast::<gtk4::Window>();
        let dialog = AlertDialog::builder()
            .heading("Remove unused model files?")
            .body("Aileron keeps all installed profiles and any files used by profiles or active downloads.")
            .build();
        dialog.add_response("cancel", "Cancel");
        dialog.add_response("remove", "Remove");
        dialog.set_response_appearance("remove", libadwaita::ResponseAppearance::Destructive);
        dialog.set_close_response("cancel");
        let parent = window.clone();
        dialog.connect_response(Some("remove"), move |_, _| {
            let parent = parent.clone();
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(|| {
                    use aileron_varlink::aileron_Models::{VarlinkClient, VarlinkClientInterface};
                    let conn = aileron_ipc::client::connect().map_err(|e| e.to_string())?;
                    VarlinkClient::new(conn).prune_unused_models().call()
                        .map(|reply| reply.removed).map_err(|e| e.to_string())
                }).await;
                let message = match result {
                    Ok(Ok(removed)) if removed.is_empty() => "No unused model files found.".to_owned(),
                    Ok(Ok(removed)) => format!("Removed:\n{}", removed.join("\n")),
                    Ok(Err(reason)) => format!("Cleanup failed: {reason}"),
                    Err(_) => "Cleanup task failed.".to_owned(),
                };
                show_message(parent.as_ref(), "Model Cleanup", &message);
            });
        });
        dialog.present(window.as_ref());
    });
    cleanup_group.add(&cleanup);
    installed_page.add(&cleanup_group);

    tasks_page.connect_map({
        let lists = lists.clone();
        move |_| refresh_readiness_list(&lists)
    });

    updates::setup(&updates_page, &lists);
    [tasks_page, library_page, installed_page, updates_page]
}

#[derive(Clone)]
struct ModelLists {
    updates: Rc<updates::Updates>,
    downloads: relm4::Sender<DownloadsMsg>,
    profiles: Box,
    readiness: Box,
    readiness_refresh_generation: RefreshGeneration,
    library: ListBox,
    library_profiles: Rc<RefCell<Option<Vec<aileron_varlink::aileron_Models::CatalogProfileInfo>>>>,
    library_query: Rc<RefCell<String>>,
    library_type_filter: Rc<Cell<LibraryTypeFilter>>,
    library_limit: Rc<Cell<usize>>,
    library_refresh_generation: RefreshGeneration,
    assignments: OperationQueue,
    models_changed: Rc<dyn Fn()>,
}

impl ModelLists {
    fn toast_overlay(&self) -> Option<libadwaita::ToastOverlay> {
        self.library
            .ancestor(libadwaita::ToastOverlay::static_type())
            .and_downcast()
    }
}

#[derive(Clone)]
struct UrlInstallRequest {
    runtime_id: String,
    url: String,
    sha256: String,
    mmproj_url: String,
    mmproj_sha256: String,
    use_cases: Vec<String>,
}

impl UrlInstallRequest {
    fn is_valid(&self) -> bool {
        !self.runtime_id.is_empty()
            && !self.url.is_empty()
            && !self.sha256.is_empty()
            && !self.use_cases.is_empty()
            && (self.mmproj_url.is_empty() == self.mmproj_sha256.is_empty())
    }
}

#[derive(Clone)]
struct ProfileDetails {
    profile_id: String,
    model_id: String,
    runtime_id: String,
    artifact_path: String,
    source: String,
    runtime_images: Vec<String>,
    use_cases: Vec<String>,
    assigned_use_cases: Vec<String>,
}

#[derive(Clone)]
struct CatalogProfileDetails {
    profile_id: String,
    model_id: String,
    llmfit_provider: String,
    parameter_count: String,
    quantization: String,
    context_length: i64,
    release_date: String,
    capabilities: Vec<String>,
    supported_languages: Vec<String>,
    spdx_license: String,
    runtime_id: String,
    tier: String,
    disk_size_gb: f64,
    min_ram_gb: f64,
    recommended_ram_gb: f64,
    min_vram_gb: f64,
    fit_score: f64,
    fit_level: String,
    run_mode: String,
    inference_runtime: String,
    memory_required_gb: f64,
    memory_available_gb: f64,
    utilization_pct: f64,
    estimated_tps: f64,
    best_quant: String,
    effective_context_length: Option<i64>,
    fit_notes: Vec<String>,
    score_quality: f64,
    score_speed: f64,
    score_fit: f64,
    score_context: f64,
    recommended: bool,
    installing: bool,
    recommendation_reason: String,
    use_cases: Vec<String>,
}

fn form_entry(title: &str) -> EntryRow {
    EntryRow::builder().title(title).build()
}

fn show_url_install_dialog(window: Option<&gtk4::Window>, lists: ModelLists) {
    let runtimes = available_runtime_ids();
    let runtime_id = form_entry("Runtime");
    if let Some(runtime) = runtimes.first() {
        runtime_id.set_text(runtime);
    }

    let url = form_entry("Model file URL");
    let sha256 = form_entry("SHA-256");
    let mmproj_url = form_entry("Vision projector URL (optional)");
    let mmproj_sha256 = form_entry("Vision projector SHA-256 (optional)");

    let use_case_box = Box::new(Orientation::Vertical, 6);
    let use_case_checks: Vec<(CheckButton, &str)> = USE_CASES
        .iter()
        .map(|&use_case| {
            let check = CheckButton::with_label(use_case);
            check.set_halign(gtk4::Align::Start);
            use_case_box.append(&check);
            (check, use_case)
        })
        .collect();

    let runtime_hint = Label::new(Some(if runtimes.is_empty() {
        "No runtimes found. Install a runtime manifest first."
    } else {
        "Runtime choices come from manifests and installed profiles."
    }));
    runtime_hint.set_wrap(true);
    runtime_hint.set_xalign(0.0);
    runtime_hint.add_css_class("dim-label");

    let fields = Box::new(Orientation::Vertical, 18);
    fields.set_margin_top(6);
    fields.set_margin_bottom(6);

    let form_group = PreferencesGroup::new();
    form_group.add(&runtime_id);
    form_group.add(&url);
    form_group.add(&sha256);
    form_group.add(&mmproj_url);
    form_group.add(&mmproj_sha256);
    fields.append(&form_group);
    fields.append(&runtime_hint);
    let use_case_label = Label::new(Some("Tasks"));
    use_case_label.set_halign(gtk4::Align::Start);
    use_case_label.add_css_class("heading");
    fields.append(&use_case_label);
    fields.append(&use_case_box);

    let dialog = AlertDialog::builder()
        .heading("Add profile")
        .body("Create an installed profile from a model file URL and runtime.")
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("install", "Install");
    dialog.set_response_appearance("install", libadwaita::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("install"));
    dialog.set_close_response("cancel");
    dialog.set_extra_child(Some(&fields));

    let window_owned = window.cloned();
    dialog.connect_response(None, move |_, response| {
        if response != "install" {
            return;
        }
        let request = UrlInstallRequest {
            runtime_id: runtime_id.text().trim().to_string(),
            url: url.text().trim().to_string(),
            sha256: sha256.text().trim().to_string(),
            mmproj_url: mmproj_url.text().trim().to_string(),
            mmproj_sha256: mmproj_sha256.text().trim().to_string(),
            use_cases: selected_use_cases(&use_case_checks),
        };
        if !request.is_valid() {
            show_message(
                window_owned.as_ref(),
                "Install needs all fields",
                "Runtime, model file URL, SHA-256, and at least one use-case are required. If you add a vision projector, provide both its URL and SHA-256.",
            );
            return;
        }
        install_url_profile(request, lists.clone(), window_owned.clone());
    });

    dialog.present(window);
}

fn refresh_library_list(lists: &ModelLists) {
    let library = &lists.library;
    let generation = lists.library_refresh_generation.begin();
    if lists.library_profiles.borrow().is_none() {
        while let Some(child) = library.first_child() {
            library.remove(&child);
        }
        let row = ActionRow::new();
        row.set_title("Loading profile library");
        row.set_subtitle("Scoring profiles against this machine.");
        library.append(&row);
    }

    let lists = lists.clone();
    glib::spawn_future_local(async move {
        let profiles = gio::spawn_blocking(move || {
            use aileron_varlink::aileron_Models::VarlinkClientInterface;

            aileron_ipc::client::connect()
                .map_err(|e| e.to_string())
                .and_then(|conn| {
                    let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
                    client.list_catalog().call().map_err(|e| e.to_string())
                })
        })
        .await
        .map_err(|_| "Profile library task failed".to_string())
        .and_then(|result| result);

        if lists.library_refresh_generation.is_current(generation) {
            render_library_list(&lists, profiles);
        }
    });
}

fn render_library_list(
    lists: &ModelLists,
    profiles: Result<aileron_varlink::aileron_Models::ListCatalog_Reply, String>,
) {
    let mut profiles = match profiles {
        Ok(reply) => reply.profiles,
        Err(reason) => {
            *lists.library_profiles.borrow_mut() = None;
            let library = &lists.library;
            while let Some(child) = library.first_child() {
                library.remove(&child);
            }
            let row = ActionRow::new();
            row.set_title("Profile library unavailable");
            row.set_subtitle(&reason);
            library.append(&row);
            return;
        }
    };

    profiles.sort_by(|a, b| {
        let rank =
            |p: &aileron_varlink::aileron_Models::CatalogProfileInfo| match p.fit_level.as_str() {
                "recommended" => 0,
                "fits_minimum" => 1,
                "too_large" => 3,
                _ if p.recommended => 0,
                _ => 2,
            };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| b.fit_score.total_cmp(&a.fit_score))
            .then_with(|| a.profile_id.cmp(&b.profile_id))
    });
    *lists.library_profiles.borrow_mut() = Some(profiles);
    render_cached_library_list(lists);
}

fn render_cached_library_list(lists: &ModelLists) {
    let library = &lists.library;
    if lists.library_profiles.borrow().is_none() {
        return;
    }
    while let Some(child) = library.first_child() {
        library.remove(&child);
    }

    append_library_page(lists, 0);
}

fn append_library_page(lists: &ModelLists, offset: usize) {
    let limit = lists.library_limit.get();
    let library = &lists.library;
    let cached = lists.library_profiles.borrow();
    let Some(profiles) = cached.as_ref() else {
        return;
    };
    if profiles.is_empty() {
        let row = ActionRow::new();
        row.set_title("No profiles found");
        row.set_subtitle(
            "Aileron finds profiles automatically. Check that the runtime manifests are installed.",
        );
        library.append(&row);
        return;
    }

    let type_filter = lists.library_type_filter.get();
    let query = lists.library_query.borrow();
    let mut matching_profiles = profiles
        .iter()
        .filter(|profile| library_profile_matches(profile, type_filter, &query))
        .skip(offset)
        .peekable();

    if matching_profiles.peek().is_none() {
        let empty = libadwaita::StatusPage::builder()
            .icon_name("system-search-symbolic")
            .title("No Matching Profiles")
            .description("Try another model name or select a different profile type.")
            .build();
        empty.add_css_class("compact");
        library.append(
            &gtk4::ListBoxRow::builder()
                .activatable(false)
                .child(&empty)
                .build(),
        );
        return;
    }

    for profile in matching_profiles.by_ref().take(limit - offset).cloned() {
        let row = ActionRow::new();
        row.set_use_markup(false);
        let name = profile.llmfit_model_id.trim();
        let (source, model_name) = name.rsplit_once('/').unwrap_or(("", name));
        row.set_title(if model_name.is_empty() {
            &profile.profile_id
        } else {
            model_name
        });
        let recommendation_reason = profile.recommendation_reason.clone();
        let recommended = if profile.installing {
            "Installing"
        } else {
            fit_label(&profile.fit_level, profile.recommended)
        };
        let score = fit_score_label(profile.fit_score)
            .filter(|_| !profile.installing)
            .map(|score| format!(" ({score})"))
            .unwrap_or_default();
        let kind = model_kind(&profile.runtime_id, &profile.use_cases);
        let identity = [
            source,
            kind,
            profile.quantization.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        row.set_subtitle(&format!("{identity}\n{recommended}{score}"));
        let size = Label::new(Some(&format_size(profile.disk_size_gb)));
        size.add_css_class("numeric");
        size.set_tooltip_text(Some("Install size"));
        row.add_suffix(&size);
        row.set_tooltip_text(Some(&recommendation_reason));

        let score_components = profile.score_components.unwrap_or({
            aileron_varlink::aileron_Models::FitScoreComponents {
                quality: 0.0,
                speed: 0.0,
                fit: 0.0,
                context: 0.0,
            }
        });
        let details = CatalogProfileDetails {
            profile_id: profile.profile_id.clone(),
            model_id: profile.model_id,
            llmfit_provider: profile.llmfit_provider.unwrap_or_default(),
            parameter_count: profile.parameter_count.unwrap_or_default(),
            quantization: profile.quantization.unwrap_or_default(),
            context_length: profile.context_length.unwrap_or_default(),
            release_date: profile.release_date.unwrap_or_default(),
            capabilities: profile.capabilities.unwrap_or_default(),
            supported_languages: profile.supported_languages.unwrap_or_default(),
            spdx_license: profile.spdx_license.unwrap_or_default(),
            runtime_id: profile.runtime_id,
            tier: profile.tier,
            disk_size_gb: profile.disk_size_gb,
            min_ram_gb: profile.min_ram_gb,
            recommended_ram_gb: profile.recommended_ram_gb,
            min_vram_gb: profile.min_vram_gb,
            fit_score: profile.fit_score,
            fit_level: profile.fit_level,
            run_mode: profile.run_mode.unwrap_or_default(),
            inference_runtime: profile.inference_runtime.unwrap_or_default(),
            memory_required_gb: profile.memory_required_gb.unwrap_or_default(),
            memory_available_gb: profile.memory_available_gb.unwrap_or_default(),
            utilization_pct: profile.utilization_pct.unwrap_or_default(),
            estimated_tps: profile.estimated_tps.unwrap_or_default(),
            best_quant: profile.best_quant.unwrap_or_default(),
            effective_context_length: profile.effective_context_length,
            fit_notes: profile.fit_notes.unwrap_or_default(),
            score_quality: score_components.quality,
            score_speed: score_components.speed,
            score_fit: score_components.fit,
            score_context: score_components.context,
            recommended: profile.recommended,
            installing: profile.installing,
            recommendation_reason,
            use_cases: profile.use_cases,
        };

        row.set_activatable(true);
        row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
        let lists = lists.clone();
        row.connect_activated(move |row| {
            let window = row.root().and_downcast::<gtk4::Window>();
            show_catalog_profile_details(window.as_ref(), &row.title(), &details, &lists);
        });
        library.append(&row);
    }
    if matching_profiles.peek().is_some() {
        let more = libadwaita::ButtonRow::builder()
            .title("Show More Profiles")
            .build();
        let lists = lists.clone();
        more.connect_activated(move |row| {
            lists.library.remove(row);
            lists.library_limit.set(limit + LIBRARY_PAGE_SIZE);
            append_library_page(&lists, limit);
            if let Some(first) = lists.library.row_at_index(limit as i32) {
                first.grab_focus();
            }
        });
        library.append(&more);
    }
}

fn show_catalog_profile_details(
    window: Option<&gtk4::Window>,
    model_name: &str,
    details: &CatalogProfileDetails,
    lists: &ModelLists,
) {
    let page = PreferencesPage::new();
    let fit = PreferencesGroup::builder()
        .title("On This Computer")
        .build();
    let summary = ListBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    add_detail_row(
        &summary,
        "Model fit",
        fit_label(&details.fit_level, details.recommended),
    );
    add_detail_row(&summary, "Install size", &format_size(details.disk_size_gb));
    add_detail_row(
        &summary,
        "Tasks",
        &details
            .use_cases
            .iter()
            .map(|task| task_name(task))
            .collect::<Vec<_>>()
            .join(", "),
    );
    fit.add(&summary);
    if !details.recommendation_reason.is_empty() {
        fit.add(
            &Label::builder()
                .label(&details.recommendation_reason)
                .xalign(0.0)
                .wrap(true)
                .margin_top(12)
                .build(),
        );
    }
    page.add(&fit);
    let list = ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::None);
    list.add_css_class("boxed-list");
    add_detail_row(&list, "Profile", &details.profile_id);
    add_detail_row(&list, "Model", &details.model_id);
    if !details.llmfit_provider.is_empty() {
        add_detail_row(&list, "Provider", &details.llmfit_provider);
    }
    if !details.parameter_count.is_empty() {
        add_detail_row(&list, "Parameters", &details.parameter_count);
    }
    if !details.spdx_license.is_empty() {
        add_detail_row(&list, "License", &details.spdx_license);
    }
    if !details.release_date.is_empty() {
        add_detail_row(&list, "Release date", &details.release_date);
    }
    if !details.capabilities.is_empty() {
        add_detail_row(
            &list,
            "Capabilities",
            &capability_labels(&details.capabilities),
        );
    }
    if !details.supported_languages.is_empty() {
        add_detail_row(&list, "Languages", &details.supported_languages.join(", "));
    }
    add_detail_row(&list, "Runtime", &details.runtime_id);
    add_detail_row(&list, "Tier", &details.tier);
    if !details.quantization.is_empty() {
        add_detail_row(&list, "Quantization", &details.quantization);
    }
    if details.context_length > 0 {
        add_detail_row(
            &list,
            "Advertised maximum context",
            &format_tokens(details.context_length),
        );
    }
    if let Some(tokens) = details.effective_context_length {
        add_detail_row(&list, "Estimated usable context", &format_tokens(tokens));
    }
    add_detail_row(
        &list,
        "Published minimum RAM",
        &format!("{:.1} GB", details.min_ram_gb),
    );
    if details.recommended_ram_gb > 0.0 {
        add_detail_row(
            &list,
            "Published recommended RAM",
            &format!("{:.1} GB", details.recommended_ram_gb),
        );
    }
    if details.min_vram_gb > 0.0 {
        add_detail_row(
            &list,
            "Published VRAM target",
            &format!("{:.1} GB", details.min_vram_gb),
        );
    }
    if details.fit_score > 0.0 {
        add_detail_row(&list, "Fit", &fit_score_label(details.fit_score).unwrap());
    }
    if !details.run_mode.is_empty() || !details.inference_runtime.is_empty() {
        add_detail_row(&list, "Run path", &fit_run_path(details));
    }
    if details.memory_required_gb > 0.0 || details.memory_available_gb > 0.0 {
        add_detail_row(
            &list,
            "Estimated memory",
            &format!(
                "{:.1} GiB required / {:.1} GiB available",
                details.memory_required_gb, details.memory_available_gb
            ),
        );
    }
    if details.utilization_pct > 0.0 {
        add_detail_row(
            &list,
            "Memory use",
            &format!("{:.0}%", details.utilization_pct),
        );
    }
    if details.estimated_tps > 0.0 {
        add_detail_row(
            &list,
            "Estimated speed",
            &format!("{:.1} tok/s", details.estimated_tps),
        );
    }
    if !details.best_quant.is_empty() {
        add_detail_row(&list, "Best quant", &details.best_quant);
    }
    if catalog_score_components_present(details) {
        add_detail_row(&list, "Score breakdown", &score_component_summary(details));
    }
    add_detail_row(
        &list,
        "Supported use-cases",
        &join_or_none(&details.use_cases),
    );
    let fit_notes = non_empty_notes(&details.fit_notes);
    if !fit_notes.is_empty() {
        add_detail_row(&list, "Fit notes", &fit_notes);
    }

    let technical = PreferencesGroup::new();
    let disclosure = libadwaita::ExpanderRow::builder()
        .title("Technical Details")
        .build();
    disclosure.add_row(&list);
    technical.add(&disclosure);
    page.add(&technical);
    let toolbar = libadwaita::ToolbarView::new();
    toolbar.add_top_bar(&libadwaita::HeaderBar::new());
    toolbar.set_content(Some(&page));
    let install = Button::builder()
        .label(if details.installing {
            "Installing…"
        } else {
            "Install Profile"
        })
        .sensitive(!details.installing)
        .css_classes(["pill", "suggested-action"])
        .halign(gtk4::Align::Center)
        .margin_top(8)
        .margin_bottom(12)
        .build();
    toolbar.add_bottom_bar(&install);
    let dialog = libadwaita::Dialog::builder()
        .title(model_name)
        .content_width(520)
        .content_height(560)
        .child(&toolbar)
        .build();
    let profile_id = details.profile_id.clone();
    let lists = lists.clone();
    let window = window.cloned();
    install.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        #[strong]
        window,
        move |button| {
            button.set_sensitive(false);
            dialog.close();
            install_catalog_profile(profile_id.clone(), lists.clone(), window.clone());
        }
    ));
    dialog.present(window.as_ref());
    if details.installing {
        let button = install.downgrade();
        let profile_id = details.profile_id.clone();
        glib::spawn_future_local(async move {
            loop {
                let status =
                    gio::spawn_blocking(super::active_installs::load_active_installs).await;
                let Some(button) = button.upgrade().filter(|button| button.root().is_some()) else {
                    return;
                };
                match status {
                    Ok(Ok(rows)) if rows.contains(&profile_id) => button.set_label("Installing…"),
                    Ok(Ok(_)) => {
                        button.set_label("Install Profile");
                        button.set_sensitive(true);
                        return;
                    }
                    _ => button.set_label("Checking install status…"),
                }
                drop(button);
                glib::timeout_future_seconds(2).await;
            }
        });
    }
}

fn profile_details(model: &ProfileInfo) -> ProfileDetails {
    ProfileDetails {
        profile_id: model.profile_id.clone(),
        model_id: model.model_id.clone(),
        runtime_id: model.runtime_id.clone(),
        artifact_path: model.artifact_path.clone(),
        source: source_label(&model.source).to_string(),
        runtime_images: model
            .runtime_images
            .iter()
            .map(|image| format!("{}: {}", image.variant, image.image_ref))
            .collect(),
        use_cases: model.use_cases.clone(),
        assigned_use_cases: model.assigned_use_cases.clone(),
    }
}

fn show_profile_details(window: Option<&gtk4::Window>, details: &ProfileDetails) {
    let page = PreferencesPage::new();
    let tasks = PreferencesGroup::builder().title("Tasks").build();
    for (title, ids) in [
        ("Assigned", &details.assigned_use_cases),
        ("Supported", &details.use_cases),
    ] {
        let names = ids
            .iter()
            .map(|id| task_name(id))
            .collect::<Vec<_>>()
            .join(", ");
        tasks.add(
            &ActionRow::builder()
                .title(title)
                .use_markup(false)
                .subtitle(if names.is_empty() { "None" } else { &names })
                .build(),
        );
    }
    page.add(&tasks);
    let list = ListBox::new();
    list.set_selection_mode(gtk4::SelectionMode::None);
    list.add_css_class("boxed-list");

    add_detail_row(&list, "Model", &details.model_id);
    add_detail_row(&list, "Runtime", &details.runtime_id);
    add_detail_row(&list, "Source", &details.source);
    add_detail_row(&list, "Artifact directory", &details.artifact_path);
    add_detail_row(&list, "Runtime images", &details.runtime_images.join("\n"));
    add_detail_row(
        &list,
        "Supported use-cases",
        &join_or_none(&details.use_cases),
    );
    add_detail_row(
        &list,
        "Assigned use-cases",
        &join_or_none(&details.assigned_use_cases),
    );

    let technical = PreferencesGroup::new();
    let disclosure = libadwaita::ExpanderRow::builder()
        .title("Technical Details")
        .build();
    disclosure.add_row(&list);
    technical.add(&disclosure);
    page.add(&technical);
    let toolbar = libadwaita::ToolbarView::new();
    toolbar.add_top_bar(&libadwaita::HeaderBar::new());
    toolbar.set_content(Some(&page));
    let dialog = libadwaita::Dialog::builder()
        .title(&details.profile_id)
        .content_width(480)
        .content_height(420)
        .child(&toolbar)
        .build();
    dialog.present(window);
}

fn add_detail_row(list: &ListBox, title: &str, value: &str) {
    let row = ActionRow::new();
    row.set_use_markup(false);
    row.add_css_class("property");
    row.set_title(title);
    row.set_subtitle(value);
    list.append(&row);
}

fn model_kind(runtime_id: &str, use_cases: &[String]) -> &'static str {
    if use_cases
        .iter()
        .any(|use_case| use_case.starts_with("vision."))
    {
        "Vision"
    } else if use_cases
        .iter()
        .any(|use_case| use_case.starts_with("speech."))
    {
        "Speech"
    } else if runtime_id.starts_with("llm-")
        || use_cases
            .iter()
            .any(|use_case| use_case.starts_with("language."))
    {
        "Text"
    } else {
        "Runtime"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LibraryTypeFilter {
    All,
    Text,
    Vision,
    Speech,
    Runtime,
}

impl LibraryTypeFilter {
    fn from_selected(selected: u32) -> Self {
        match selected {
            1 => Self::Text,
            2 => Self::Vision,
            3 => Self::Speech,
            4 => Self::Runtime,
            _ => Self::All,
        }
    }
}

fn library_profile_matches(
    profile: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    type_filter: LibraryTypeFilter,
    query: &str,
) -> bool {
    let type_matches = match type_filter {
        LibraryTypeFilter::All => true,
        LibraryTypeFilter::Text => model_kind(&profile.runtime_id, &profile.use_cases) == "Text",
        LibraryTypeFilter::Vision => {
            model_kind(&profile.runtime_id, &profile.use_cases) == "Vision"
        }
        LibraryTypeFilter::Speech => {
            model_kind(&profile.runtime_id, &profile.use_cases) == "Speech"
        }
        LibraryTypeFilter::Runtime => {
            model_kind(&profile.runtime_id, &profile.use_cases) == "Runtime"
        }
    };
    if !type_matches {
        return false;
    }

    let query = query.trim().to_lowercase();
    query.is_empty()
        || [
            Some(profile.profile_id.as_str()),
            Some(profile.model_id.as_str()),
            Some(profile.llmfit_model_id.as_str()),
            profile.llmfit_provider.as_deref(),
            Some(profile.runtime_id.as_str()),
        ]
        .into_iter()
        .flatten()
        .chain(
            profile
                .capabilities
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(String::as_str),
        )
        .chain(
            profile
                .supported_languages
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(String::as_str),
        )
        .chain(profile.use_cases.iter().map(String::as_str))
        .any(|value| value.to_lowercase().contains(&query))
}

fn fit_label(fit_level: &str, recommended: bool) -> &'static str {
    match fit_level {
        "recommended" => "Recommended",
        "fits_minimum" => "Fits minimum",
        "too_large" => "Too large",
        "unknown" => "Unknown fit",
        _ if recommended => "Recommended",
        _ => "Optional",
    }
}

fn fit_score_label(score: f64) -> Option<String> {
    if score > 0.0 {
        Some(format!("{score:.0}/100"))
    } else {
        None
    }
}

fn capability_labels(capabilities: &[String]) -> String {
    capabilities
        .iter()
        .map(|capability| capability_label(capability).to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

fn capability_label(capability: &str) -> &str {
    match capability {
        "vision" => "Vision",
        "tool_use" => "Tool use",
        "audio" => "Audio",
        _ => capability,
    }
}

fn format_tokens(tokens: i64) -> String {
    format!("{tokens} tokens")
}

fn fit_run_path(details: &CatalogProfileDetails) -> String {
    match (
        details.run_mode.trim().is_empty(),
        details.inference_runtime.trim().is_empty(),
    ) {
        (false, false) => format!(
            "{} on {}",
            run_mode_label(&details.run_mode),
            inference_runtime_label(&details.inference_runtime)
        ),
        (false, true) => run_mode_label(&details.run_mode).to_string(),
        (true, false) => inference_runtime_label(&details.inference_runtime).to_string(),
        (true, true) => String::new(),
    }
}

fn run_mode_label(run_mode: &str) -> &str {
    match run_mode {
        "gpu" => "GPU",
        "moe_offload" => "MoE offload",
        "cpu_offload" => "CPU offload",
        "cpu_only" => "CPU-only",
        "tensor_parallel" => "Tensor parallel",
        _ => run_mode,
    }
}

fn inference_runtime_label(runtime: &str) -> &str {
    match runtime {
        "llama_cpp" => "llama.cpp",
        "mlx" => "MLX",
        "vllm" => "vLLM",
        _ => runtime,
    }
}

fn catalog_score_components_present(details: &CatalogProfileDetails) -> bool {
    details.score_quality > 0.0
        || details.score_speed > 0.0
        || details.score_fit > 0.0
        || details.score_context > 0.0
}

fn score_component_summary(details: &CatalogProfileDetails) -> String {
    let speed = if details.estimated_tps > 0.0 {
        format!(", speed {:.0}", details.score_speed)
    } else {
        String::new()
    };
    format!(
        "Quality {:.0}{speed}, fit {:.0}, context {:.0}",
        details.score_quality, details.score_fit, details.score_context
    )
}

fn non_empty_notes(notes: &[String]) -> String {
    notes
        .iter()
        .filter_map(|note| {
            let note = note.trim();
            (!note.is_empty()).then_some(note)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_size(gb: f64) -> String {
    if gb >= 0.1 {
        format!("{gb:.1} GiB")
    } else {
        format!("{:.0} MiB", gb * 1024.0)
    }
}

fn assignment_count(use_cases: &[String]) -> String {
    match use_cases.len() {
        0 => "Unassigned".to_string(),
        1 => "1 task".to_string(),
        n => format!("{n} tasks"),
    }
}

fn join_or_none(values: &[String]) -> String {
    if values.is_empty() {
        "none".to_string()
    } else {
        values.join(", ")
    }
}

fn selected_use_cases(checks: &[(CheckButton, &str)]) -> Vec<String> {
    checks
        .iter()
        .filter(|(check, _)| check.is_active())
        .map(|(_, use_case)| (*use_case).to_string())
        .collect()
}

fn profile_availability(use_case: &str) -> String {
    use aileron_varlink::aileron_Inference::VarlinkClientInterface;
    let Ok(conn) = aileron_ipc::client::connect() else {
        return "Unavailable: daemon not reachable".to_string();
    };
    let mut client = aileron_varlink::aileron_Inference::VarlinkClient::new(conn);
    match client
        .get_use_case_availability(crate::APP_ID.to_string(), use_case.to_owned())
        .call()
    {
        Ok(reply) if reply.availability.is_available => "Available".to_string(),
        Ok(reply) => format!("Unavailable: {}", reply.availability.reason),
        Err(e) => format!("Unavailable: {e}"),
    }
}

fn show_message(window: Option<&gtk4::Window>, heading: &str, body: &str) {
    let dialog = AlertDialog::builder().heading(heading).body(body).build();
    dialog.add_response("ok", "OK");
    dialog.set_default_response(Some("ok"));
    dialog.present(window);
}

fn available_runtime_ids() -> Vec<String> {
    use aileron_varlink::aileron_Models::VarlinkClientInterface;
    let Ok(conn) = aileron_ipc::client::connect() else {
        return Vec::new();
    };
    let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
    let mut runtimes = Vec::new();
    if let Ok(reply) = client.list_runtime_manifests().call() {
        runtimes.extend(reply.runtimes.into_iter().map(|runtime| runtime.runtime_id));
    }
    if let Ok(reply) = client.list().call() {
        runtimes.extend(reply.profiles.into_iter().map(|profile| profile.runtime_id));
    }
    runtimes.sort();
    runtimes.dedup();
    runtimes
}

fn install_url_profile(
    request: UrlInstallRequest,
    lists: ModelLists,
    window: Option<gtk4::Window>,
) {
    run_profile_install(None, lists, window, "Profile installed", move || {
        use aileron_varlink::aileron_Models::VarlinkClientInterface;

        let conn = aileron_ipc::client::connect().map_err(|e| e.to_string())?;
        let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
        let mut install_call = client.install_url_profile(
            request.runtime_id,
            request.url,
            request.sha256,
            request.mmproj_url,
            request.mmproj_sha256,
            request.use_cases,
        );
        let call = install_call.more().map_err(|e| e.to_string())?;
        completed_install(call.map(|reply| {
            reply
                .map(|r| (r.progress.done, r.auto_assigned, r.conflicts))
                .map_err(|e| e.to_string())
        }))
    });
}

fn install_catalog_profile(profile_id: String, lists: ModelLists, window: Option<gtk4::Window>) {
    run_profile_install(
        Some(profile_id.clone()),
        lists,
        window,
        "Profile installed",
        move || {
            use aileron_varlink::aileron_Models::VarlinkClientInterface;

            let conn = aileron_ipc::client::connect().map_err(|e| e.to_string())?;
            let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
            let mut install_call = client.install_manifest(profile_id);
            let call = install_call.more().map_err(|e| e.to_string())?;
            completed_install(call.map(|reply| {
                reply
                    .map(|r| (r.progress.done, r.auto_assigned, r.conflicts))
                    .map_err(|e| e.to_string())
            }))
        },
    );
}

type InstallResult = Result<(Vec<String>, Vec<UseCaseConflict>), String>;

fn model_update_row(
    profile_id: String,
    installed_at: String,
    lists: ModelLists,
) -> libadwaita::ButtonRow {
    let row = libadwaita::ButtonRow::builder()
        .title("Check for Updates")
        .build();
    row.connect_activated(move |button| {
        use aileron_varlink::aileron_Models::VarlinkClientInterface;
        let Some(window) = button
            .root()
            .and_then(|r| r.downcast::<gtk4::Window>().ok())
        else {
            return;
        };
        let button = button.clone();
        let lists = lists.clone();
        let id = profile_id.clone();
        let check_id = id.clone();
        let installed_at = installed_at.clone();
        button.set_sensitive(false);
        button.set_title("Checking for Updates…");
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let conn = aileron_ipc::client::connect().map_err(|e| e.to_string())?;
                let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
                client
                    .check_model_update(check_id)
                    .call()
                    .map_err(|e| e.to_string())
            })
            .await
            .unwrap_or_else(|_| Err("The update check stopped.".into()));
            button.set_sensitive(true);
            button.set_title("Check for Updates");
            updates::record_check(
                &lists,
                &id,
                &installed_at,
                result
                    .as_ref()
                    .map(|r| (r.revision.clone(), r.size_bytes))
                    .ok(),
            );
            let reply = match result {
                Ok(reply) => reply,
                Err(reason) => {
                    return show_message(
                        Some(&window),
                        "Could Not Check for Updates",
                        &install_error_message(&reason),
                    );
                }
            };
            let Some(revision) = reply.revision else {
                if let Some(overlay) = lists.toast_overlay() {
                    overlay.add_toast(libadwaita::Toast::new("Model is up to date"));
                }
                return;
            };
            confirm_model_update(id, revision, reply.size_bytes, lists, window);
        });
    });
    row
}

fn confirm_model_update(
    id: String,
    revision: String,
    size_bytes: i64,
    lists: ModelLists,
    window: gtk4::Window,
) {
    use aileron_varlink::aileron_Models::VarlinkClientInterface;
    let dialog = AlertDialog::builder()
        .heading("Update Model?")
        .body(format!(
            "Download the new version of {id}? The model files total {}.",
            super::installed_size(size_bytes)
        ))
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("update", "Update");
    dialog.set_response_appearance("update", libadwaita::ResponseAppearance::Suggested);
    dialog.set_close_response("cancel");
    let parent = window.clone();
    dialog.connect_response(Some("update"), move |_, _| {
        let id = id.clone();
        let revision = revision.clone();
        updates::install_started(&lists, &id);
        run_profile_install(
            Some(id.clone()),
            lists.clone(),
            Some(parent.clone()),
            "Model updated",
            move || {
                let conn = aileron_ipc::client::connect().map_err(|e| e.to_string())?;
                let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
                client
                    .update_model(id, revision)
                    .call()
                    .map_err(|e| e.to_string())?;
                Ok((Vec::new(), Vec::new()))
            },
        );
    });
    dialog.present(Some(&window));
}

fn completed_install(
    replies: impl Iterator<Item = Result<(bool, Vec<String>, Vec<UseCaseConflict>), String>>,
) -> InstallResult {
    for reply in replies {
        let (done, assigned, conflicts) = reply?;
        if done {
            return Ok((assigned, conflicts));
        }
    }
    Err("Install ended without a completion reply.".into())
}

fn run_profile_install(
    profile: Option<String>,
    lists: ModelLists,
    window: Option<gtk4::Window>,
    success: &'static str,
    install: impl FnOnce() -> InstallResult + Send + 'static,
) {
    lists
        .downloads
        .emit(DownloadsMsg::InstallStarted(profile.clone()));
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(install).await;
        if let Some(id) = &profile {
            lists.updates.installing.borrow_mut().remove(id);
        }
        lists.downloads.emit(DownloadsMsg::InstallFinished(profile));
        refresh_model_page(&lists);

        match result {
            Ok(Ok((auto_assigned, conflicts))) => {
                if !conflicts.is_empty() {
                    show_pull_result_dialog(window.as_ref(), auto_assigned, conflicts, lists);
                } else if let Some(overlay) = lists.toast_overlay() {
                    overlay.add_toast(
                        libadwaita::Toast::builder()
                            .title(success)
                            .button_label("View Profiles")
                            .action_name("win.visit")
                            .action_target(&"installed".to_variant())
                            .build(),
                    );
                }
            }
            Ok(Err(reason)) if is_non_error_install_result(&reason) => {}
            Ok(Err(reason)) => show_message(
                window.as_ref(),
                "Install failed",
                &install_error_message(&reason),
            ),
            Err(_) => show_message(window.as_ref(), "Install failed", "Install task failed"),
        }
    });
}

fn is_non_error_install_result(reason: &str) -> bool {
    reason.contains("install already running") || reason.contains("install cancelled")
}

fn install_error_message(reason: &str) -> String {
    let reason = extract_varlink_reason(reason).unwrap_or(reason).trim();
    if let Some(image_ref) = reason.strip_prefix("local runtime image is not built: ") {
        return format!(
            "The required local runtime image is missing:\n\n{image_ref}\n\nBuild or tag this runtime image, then try the install again."
        );
    }
    reason.to_string()
}

fn extract_varlink_reason(reason: &str) -> Option<&str> {
    let marker = "reason: \"";
    let start = reason.find(marker)? + marker.len();
    let rest = &reason[start..];
    let end = rest.find('\"')?;
    Some(&rest[..end])
}

fn delete_profile(
    profile_id: String,
    force: bool,
    lists: ModelLists,
    window: Option<gtk4::Window>,
) {
    use aileron_varlink::aileron_Models::VarlinkClientInterface;

    let result = aileron_ipc::client::connect()
        .map_err(|e| e.to_string())
        .and_then(|conn| {
            let mut c = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
            c.delete_profile(profile_id.clone(), force)
                .call()
                .map_err(|e| e.to_string())
        });

    match result {
        Ok(reply) => {
            refresh_model_page(&lists);
            if let Some(error) = reply.cleanup_error {
                show_message(
                    window.as_ref(),
                    "Profile deleted",
                    &format!(
                        "Could not remove the model files: {error}\n\nChoose \"Remove Unused Model Files…\" to retry."
                    ),
                );
            }
        }
        Err(reason) if !force && reason.contains("ProfileInUse") => {
            let dialog = AlertDialog::builder()
                .heading("Profile is in use")
                .body("This profile is assigned or has active sessions. Delete it anyway?")
                .build();
            dialog.add_response("cancel", "Cancel");
            dialog.add_response("delete", "Delete anyway");
            dialog.set_response_appearance("delete", libadwaita::ResponseAppearance::Destructive);
            dialog.set_close_response("cancel");

            let window_for_response = window.clone();
            dialog.connect_response(None, move |_, response| {
                if response == "delete" {
                    delete_profile(
                        profile_id.clone(),
                        true,
                        lists.clone(),
                        window_for_response.clone(),
                    );
                }
            });
            dialog.present(window.as_ref());
        }
        Err(reason) => show_message(window.as_ref(), "Delete failed", &reason),
    }
}

fn refresh_model_page(lists: &ModelLists) {
    updates::refresh(lists, false);
    refresh_readiness_list(lists);
    refresh_library_list(lists);
    refresh_model_list(lists);
    (lists.models_changed)();
}

fn refresh_readiness_list(lists: &ModelLists) {
    let generation = lists.readiness_refresh_generation.begin();
    let list_box = &lists.readiness;
    while let Some(child) = list_box.first_child() {
        list_box.remove(&child);
    }
    let row = ActionRow::new();
    row.set_title("Loading tasks");
    row.set_subtitle("Checking installed and recommended profiles.");
    let loading = PreferencesGroup::new();
    loading.add(&row);
    list_box.append(&loading);

    let lists = lists.clone();
    glib::spawn_future_local(async move {
        let result = gio::spawn_blocking(move || {
            use aileron_varlink::aileron_Models::VarlinkClientInterface;

            aileron_ipc::client::connect()
                .map_err(|e| e.to_string())
                .and_then(|conn| {
                    let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
                    let profiles = client.list().call().map_err(|e| e.to_string())?.profiles;
                    let catalog = client
                        .list_catalog()
                        .call()
                        .map_err(|e| e.to_string())?
                        .profiles;
                    Ok::<_, String>((profiles, catalog))
                })
        })
        .await
        .map_err(|_| "Task readiness check failed".to_string())
        .and_then(|result| result);

        if lists.readiness_refresh_generation.is_current(generation) {
            render_readiness_list(&lists, result);
        }
    });
}

fn render_readiness_list(
    lists: &ModelLists,
    result: Result<
        (
            Vec<aileron_varlink::aileron_Models::ProfileInfo>,
            Vec<aileron_varlink::aileron_Models::CatalogProfileInfo>,
        ),
        String,
    >,
) {
    let list_box = &lists.readiness;
    while let Some(child) = list_box.first_child() {
        list_box.remove(&child);
    }

    let (profiles, catalog) = match result {
        Ok(data) => data,
        Err(reason) => {
            let row = ActionRow::new();
            row.set_title("Cannot load task readiness");
            row.set_subtitle(&format!(
                "Could not retrieve profiles from the Aileron daemon: {reason}"
            ));
            let retry = Button::with_label("Retry");
            retry.set_valign(gtk4::Align::Center);
            let lists = lists.clone();
            retry.connect_clicked(move |_| refresh_readiness_list(&lists));
            row.add_suffix(&retry);
            let error = PreferencesGroup::new();
            error.add(&row);
            list_box.append(&error);
            return;
        }
    };

    let profiles = Rc::new(profiles);
    let catalog = Rc::new(catalog);
    let assigned: HashSet<&str> = profiles
        .iter()
        .flat_map(|profile| profile.assigned_use_cases.iter().map(String::as_str))
        .collect();

    let mut rows = Vec::new();
    for &use_case in USE_CASES {
        if let Some(profile) = profiles
            .iter()
            .find(|profile| profile.assigned_use_cases.iter().any(|uc| uc == use_case))
        {
            let row = task_row(
                use_case,
                if profile.runtime_missing == Some(true) {
                    "Runtime missing"
                } else {
                    "Assigned"
                },
            );
            row.set_subtitle(&assigned_task_subtitle(profile, &catalog, use_case));
            let current = profile.clone();
            let catalog = catalog.clone();
            let profiles = profiles.clone();
            let lists = lists.clone();
            row.connect_activated(move |row| {
                show_assigned_task(row, use_case, &current, &profiles, &catalog, &lists);
            });
            rows.push((readiness_sort_key("Ready"), use_case, row));
            continue;
        }

        if let Some(profile) = profiles
            .iter()
            .find(|profile| profile.use_cases.iter().any(|uc| uc == use_case))
        {
            if let Some(candidate) =
                better_catalog_candidate(&catalog, &profile.profile_id, use_case)
            {
                let detail = current_task_detail(profile, &catalog, use_case);
                let action_hint =
                    better_action_hint(&catalog, &profile.profile_id, candidate, use_case);
                let tooltip =
                    better_candidate_tooltip(Some(profile), &catalog, candidate, use_case);
                let button = recommendation_button(candidate, profiles.as_slice(), use_case, lists);
                let row = readiness_row(
                    use_case,
                    "Installed",
                    Some(&profile.profile_id),
                    &detail,
                    Some(button),
                    Some(&format!("{action_hint} with {}", candidate.profile_id)),
                    Some(&tooltip),
                );
                rows.push((readiness_sort_key("Installed"), use_case, row));
            } else {
                let button = Button::with_label("Assign");
                button.set_valign(gtk4::Align::Center);
                let profile_id = profile.profile_id.clone();
                let assigned_use_case = use_case.to_string();
                let lists_for_assign = lists.clone();
                button.connect_clicked(move |btn| {
                    let window = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
                    assign_tasks(
                        vec![(profile_id.clone(), assigned_use_case.clone())],
                        lists_for_assign.clone(),
                        window,
                    );
                });
                let row = readiness_row(
                    use_case,
                    "Installed",
                    Some(&profile.profile_id),
                    &current_task_detail(profile, &catalog, use_case),
                    Some(button),
                    None,
                    None,
                );
                rows.push((readiness_sort_key("Installed"), use_case, row));
            }
            continue;
        }

        let candidate = best_missing_candidate(&catalog, &assigned, use_case);

        if let Some(profile) = candidate {
            let button = Button::with_label(&install_label(profile));
            button.set_valign(gtk4::Align::Center);
            button.set_sensitive(!profile.installing);
            let profile_id = profile.profile_id.clone();
            let lists_for_install = lists.clone();
            button.connect_clicked(move |btn| {
                btn.set_sensitive(false);
                let window = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
                install_catalog_profile(profile_id.clone(), lists_for_install.clone(), window);
            });
            let row = task_row(
                use_case,
                if profile.installing {
                    "Installing"
                } else {
                    "Not assigned"
                },
            );
            attach_recommendation(&row, profile, use_case, button);
            row.set_subtitle(&missing_task_subtitle(profile));
            rows.push((readiness_sort_key("Not assigned"), use_case, row));
        } else {
            let row = readiness_row(
                use_case,
                "Missing",
                None,
                "The library has no compatible profile for this task.",
                None,
                None,
                None,
            );
            rows.push((readiness_sort_key("Missing"), use_case, row));
        }
    }

    rows.sort_by_key(|(sort_key, _, _)| *sort_key);
    for kind in ["Text", "Speech", "Vision", "Task"] {
        let group = PreferencesGroup::builder().title(kind).build();
        let mut count = 0;
        let mut ready = 0;
        for (_, task, row) in &rows {
            if use_case_kind(task) == kind {
                group.add(row);
                count += 1;
                ready += usize::from(assigned.contains(task));
            }
        }
        if count > 0 {
            let count = Label::new(Some(&format!("{ready} of {count} assigned")));
            count.add_css_class("dim-label");
            group.set_header_suffix(Some(&count));
            list_box.append(&group);
        }
    }
}

fn readiness_sort_key(status: &str) -> u8 {
    if status == "Ready" { 1 } else { 0 }
}

fn task_row(use_case: &str, label: &str) -> ActionRow {
    let row = ActionRow::builder()
        .title(task_name(use_case))
        .activatable(true)
        .use_markup(false)
        .tooltip_text(use_case)
        .build();
    let state = Label::new(Some(label));
    state.add_css_class("dim-label");
    row.add_suffix(&state);
    row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
    row
}

fn assigned_task_subtitle(
    profile: &ProfileInfo,
    catalog: &[CatalogProfileInfo],
    task: &str,
) -> String {
    let id = &profile.profile_id;
    if better_catalog_candidate(catalog, id, task).is_some() {
        return format!("{id} · Higher-fit option available");
    }
    if catalog
        .iter()
        .find(|candidate| candidate.profile_id == *id)
        .is_some_and(|candidate| {
            fit_label(&candidate.fit_level, candidate.recommended) == "Recommended"
        })
    {
        return format!("{id} · Recommended");
    }
    id.clone()
}

fn missing_task_subtitle(profile: &CatalogProfileInfo) -> String {
    let id = &profile.profile_id;
    let size = format_size(profile.disk_size_gb);
    match fit_label(&profile.fit_level, profile.recommended) {
        "Recommended" => format!("Suggested: {id} · {size}"),
        fit => format!("{id} · {fit} · {size}"),
    }
}

fn task_alternatives<'a>(
    task: &str,
    current: &str,
    profiles: &'a [ProfileInfo],
    catalog: &[CatalogProfileInfo],
) -> (Vec<&'a ProfileInfo>, Vec<usize>) {
    let installed = profiles
        .iter()
        .filter(|p| p.profile_id != current && p.use_cases.iter().any(|uc| uc == task))
        .collect();
    let ids: HashSet<_> = profiles.iter().map(|p| p.profile_id.as_str()).collect();
    let mut available: Vec<_> = catalog
        .iter()
        .enumerate()
        .filter(|(_, p)| {
            !ids.contains(p.profile_id.as_str()) && p.use_cases.iter().any(|uc| uc == task)
        })
        .map(|(i, _)| i)
        .collect();
    let assigned = HashSet::new();
    available.sort_by(|a, b| {
        let a = &catalog[*a];
        let b = &catalog[*b];
        let rank = |p: &CatalogProfileInfo| {
            (
                comparable_task_fit_score(p, task).is_none(),
                task_fit_score(p, task) <= 0.0,
                p.disk_size_gb * 1024.0 < 0.5,
            )
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| compare_candidates(a, b, &assigned, task))
    });
    (installed, available)
}

fn show_assigned_task(
    parent: &ActionRow,
    task: &'static str,
    current: &ProfileInfo,
    profiles: &[ProfileInfo],
    catalog: &Rc<Vec<CatalogProfileInfo>>,
    lists: &ModelLists,
) {
    let page = PreferencesPage::new();
    let toolbar = libadwaita::ToolbarView::new();
    toolbar.add_top_bar(&libadwaita::HeaderBar::new());
    toolbar.set_content(Some(&page));
    let dialog = libadwaita::Dialog::builder()
        .title(task_name(task))
        .content_width(520)
        .content_height(540)
        .child(&toolbar)
        .build();
    let group = PreferencesGroup::builder()
        .title("Assigned Profile")
        .build();
    let row = ActionRow::builder()
        .use_markup(false)
        .activatable(true)
        .title(&current.profile_id)
        .subtitle(current_task_detail(current, catalog, task))
        .build();
    row.add_suffix(&gtk4::Image::from_icon_name("go-next-symbolic"));
    let details = profile_details(current);
    row.connect_activated(move |row| {
        show_profile_details(row.root().and_downcast::<gtk4::Window>().as_ref(), &details);
    });
    group.add(&row);
    if current.runtime_missing == Some(true) {
        group.add(&reinstall_runtime_row(current, lists, Some(&dialog)));
    }
    page.add(&group);

    let (installed, available) = task_alternatives(task, &current.profile_id, profiles, catalog);
    let better = better_catalog_candidate(catalog, &current.profile_id, task);
    let recommendation = better.map(|candidate| {
        let hint = better_action_hint(catalog, &current.profile_id, candidate, task);
        (
            candidate.profile_id.clone(),
            hint,
            better_candidate_tooltip(Some(current), catalog, candidate, task),
        )
    });
    if installed.is_empty() && available.is_empty() {
        group.set_description(Some("No other profiles support this task."));
        dialog.set_content_height(240);
    }
    if !installed.is_empty() {
        let group = PreferencesGroup::builder()
            .title("Other Installed Profiles")
            .build();
        for profile in installed {
            let button = Button::with_label("Assign");
            let id = profile.profile_id.clone();
            let lists = lists.clone();
            button.connect_clicked(move |btn| {
                assign_tasks(
                    vec![(id.clone(), task.into())],
                    lists.clone(),
                    btn.root().and_downcast(),
                );
            });
            group.add(&alternative_row(
                &profile.profile_id,
                current_task_detail(profile, catalog, task),
                button,
                &dialog,
                recommendation.as_ref(),
            ));
        }
        page.add(&group);
    }
    if !available.is_empty() {
        let group = PreferencesGroup::builder().title("Profile Library").build();
        let search = SearchEntry::builder()
            .placeholder_text("Search compatible profiles")
            .build();
        search.update_property(&[gtk4::accessible::Property::Label(
            "Search compatible profiles",
        )]);
        group.add(&search);
        let library = ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .css_classes(["boxed-list"])
            .margin_top(12)
            .build();
        let empty = Label::new(Some("No matching profiles"));
        empty.set_margin_top(12);
        let more = Button::with_label("Show More Profiles");
        more.set_halign(gtk4::Align::Center);
        more.set_margin_top(12);
        let catalog = catalog.clone();
        let lists = lists.clone();
        let render = Rc::new(glib::clone!(
            #[weak]
            library,
            #[weak]
            dialog,
            #[weak]
            empty,
            move |query: &str, more: &Button, offset: usize| {
                if offset == 0 {
                    library.remove_all();
                }
                let mut matches = available
                    .iter()
                    .map(|i| &catalog[*i])
                    .filter(|p| library_profile_matches(p, LibraryTypeFilter::All, query))
                    .skip(offset)
                    .peekable();
                empty.set_visible(offset == 0 && matches.peek().is_none());
                for profile in matches.by_ref().take(LIBRARY_PAGE_SIZE) {
                    let button = install_profile_button(profile, &lists, "Install");
                    let mut summary = compact_task_summary(profile, task);
                    if profile.fit_level == "too_large"
                        && comparable_task_fit_score(profile, task).is_some()
                    {
                        summary.push_str(" · Too large");
                    }
                    library.append(&alternative_row(
                        &profile.profile_id,
                        summary,
                        button,
                        &dialog,
                        recommendation.as_ref(),
                    ));
                }
                more.set_visible(matches.peek().is_some());
            }
        ));
        render("", &more, 0);
        search.connect_search_changed(glib::clone!(
            #[weak]
            more,
            #[strong]
            render,
            move |search| render(&search.text(), &more, 0)
        ));
        more.connect_clicked(glib::clone!(
            #[weak]
            search,
            #[weak]
            library,
            move |more| {
                let offset = library
                    .last_child()
                    .and_downcast::<gtk4::ListBoxRow>()
                    .map_or(0, |row| row.index() as usize + 1);
                render(&search.text(), more, offset);
            }
        ));
        group.add(&library);
        group.add(&empty);
        group.add(&more);
        page.add(&group);
    }
    dialog.present(Some(parent));
}

fn alternative_row(
    id: &str,
    detail: String,
    button: Button,
    dialog: &libadwaita::Dialog,
    recommendation: Option<&(String, String, String)>,
) -> ActionRow {
    let row = ActionRow::builder()
        .use_markup(false)
        .title(id)
        .subtitle(&detail)
        .build();
    if let Some((_, hint, reason)) = recommendation.filter(|(candidate, _, _)| candidate == id) {
        row.set_subtitle(&format!("{detail}\n{hint}"));
        row.set_tooltip_text(Some(reason));
        button.add_css_class("suggested-action");
    }
    button.set_valign(gtk4::Align::Center);
    button.connect_clicked(glib::clone!(
        #[weak]
        dialog,
        move |_| {
            dialog.close();
        }
    ));
    row.add_suffix(&button);
    row
}

fn install_label(profile: &CatalogProfileInfo) -> String {
    if profile.installing {
        "Installing…".into()
    } else if profile.disk_size_gb * 1024.0 >= 0.5 {
        format!("Install ({})", format_size(profile.disk_size_gb))
    } else {
        "Install".into()
    }
}

fn recommendation_name(profile: &CatalogProfileInfo) -> String {
    let id = profile
        .llmfit_model_id
        .trim()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    if id.is_empty() {
        return profile.profile_id.clone();
    }
    id.split('-')
        .filter(|word| !word.is_empty())
        .map(|word| {
            if word.starts_with(|c: char| c.is_ascii_digit()) {
                return word.to_ascii_uppercase();
            }
            let mut chars = word.chars();
            match chars.next() {
                Some(c) if c.is_ascii_lowercase() => {
                    format!("{}{}", c.to_ascii_uppercase(), chars.as_str())
                }
                _ => word.to_owned(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn attach_recommendation(
    row: &ActionRow,
    profile: &CatalogProfileInfo,
    task: &str,
    button: Button,
) {
    let page = PreferencesPage::new();
    let heading = PreferencesGroup::new();
    let identity = Box::new(Orientation::Vertical, 4);
    identity.append(
        &Label::builder()
            .label(recommendation_name(profile))
            .css_classes(["title-2"])
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .justify(gtk4::Justification::Center)
            .build(),
    );
    if let Some(provider) = profile.llmfit_provider.as_deref().filter(|s| !s.is_empty()) {
        let publisher = Label::new(Some(provider));
        publisher.add_css_class("dim-label");
        publisher.set_wrap(true);
        identity.append(&publisher);
    }
    heading.add(&identity);
    page.add(&heading);

    let group = PreferencesGroup::new();
    let status = fit_label(&profile.fit_level, profile.recommended);
    let fit = ActionRow::builder().title(status).use_markup(false).build();
    let (icon, style) = match profile.fit_level.as_str() {
        "recommended" => ("object-select-symbolic", "success"),
        "too_large" => ("dialog-warning-symbolic", "error"),
        "fits_minimum" => ("dialog-information-symbolic", "warning"),
        _ => ("dialog-question-symbolic", "dim-label"),
    };
    let symbol = gtk4::Image::from_icon_name(icon);
    symbol.add_css_class(style);
    fit.add_prefix(&symbol);
    if let Some(score) = fit_score_label(task_fit_score(profile, task)) {
        let value = Label::new(Some(&score));
        value.add_css_class("heading");
        fit.add_suffix(&value);
    }
    group.add(&fit);
    let estimate = profile
        .memory_required_gb
        .zip(profile.memory_available_gb)
        .filter(|(required, available)| *required > 0.0 && *available > 0.0);
    if let Some((required, available)) = estimate {
        let memory = Box::new(Orientation::Vertical, 8);
        memory.set_margin_top(12);
        memory.set_margin_bottom(14);
        memory.set_margin_start(14);
        memory.set_margin_end(14);
        let labels = Box::new(Orientation::Horizontal, 8);
        let title = Label::builder()
            .label("Memory estimate")
            .hexpand(true)
            .xalign(0.0)
            .wrap(true)
            .build();
        labels.append(&title);
        let amount = format!("{required:.1} of {available:.1} GiB");
        let value = Label::new(Some(&amount));
        value.add_css_class("dim-label");
        labels.append(&value);
        memory.append(&labels);
        let bar = gtk4::ProgressBar::builder()
            .fraction((required / available).min(1.0))
            .build();
        memory.append(&bar);
        group.add(
            &gtk4::ListBoxRow::builder()
                .activatable(false)
                .selectable(false)
                .child(&memory)
                .build(),
        );
    } else if !profile.recommendation_reason.is_empty() {
        fit.set_subtitle(&profile.recommendation_reason);
    }
    let technical = libadwaita::ExpanderRow::builder()
        .title("Technical Details")
        .build();
    let details = ActionRow::builder()
        .use_markup(false)
        .title(&profile.profile_id)
        .build();
    details.set_subtitle(&task_memory_requirements(profile).join("\n"));
    technical.add_row(&details);
    if estimate.is_some() && !profile.recommendation_reason.is_empty() {
        technical.add_row(
            &ActionRow::builder()
                .use_markup(false)
                .title("Estimate")
                .subtitle(&profile.recommendation_reason)
                .build(),
        );
    }
    group.add(&technical);
    page.add(&group);
    let dialog = attach_task_dialog(row, task, &page, Some(button));
    let expanded_height = if estimate.is_some() { 620 } else { 460 };
    technical.connect_expanded_notify(glib::clone!(
        #[weak]
        dialog,
        move |expander| dialog.set_content_height(if expander.is_expanded() {
            expanded_height
        } else {
            420
        })
    ));
}

fn readiness_row(
    use_case: &str,
    status: &str,
    profile: Option<&str>,
    detail: &str,
    button: Option<Button>,
    action_hint: Option<&str>,
    tooltip: Option<&str>,
) -> ActionRow {
    let row = task_row(
        use_case,
        match status {
            "Installed" => "Not assigned",
            "Missing" => "Unavailable",
            other => other,
        },
    );
    if let Some(id) = profile {
        let subtitle = if action_hint.is_some() {
            format!("Installed: {id} · Higher-fit option available")
        } else {
            format!("Installed: {id}")
        };
        row.set_subtitle(&subtitle);
    }
    let details = PreferencesGroup::builder()
        .title(match status {
            "Installed" => "Installed Profile",
            _ => "Profile",
        })
        .build();
    let recommendation = ActionRow::builder()
        .use_markup(false)
        .title(profile.unwrap_or("No compatible profile"))
        .subtitle(detail)
        .build();
    details.add(&recommendation);
    if let Some(hint) = action_hint {
        details.add(
            &ActionRow::builder()
                .use_markup(false)
                .title("Alternative Profile")
                .subtitle(hint)
                .build(),
        );
    }
    let page = PreferencesPage::new();
    page.add(&details);
    if let Some(reason) = tooltip.filter(|s| !s.trim().is_empty()) {
        let explanation = PreferencesGroup::builder()
            .title("About This Profile")
            .build();
        let text = Label::builder()
            .label(reason)
            .wrap(true)
            .wrap_mode(gtk4::pango::WrapMode::WordChar)
            .xalign(0.0)
            .build();
        explanation.add(&text);
        page.add(&explanation);
    }
    attach_task_dialog(&row, use_case, &page, button);
    row
}

fn attach_task_dialog(
    row: &ActionRow,
    use_case: &str,
    page: &PreferencesPage,
    button: Option<Button>,
) -> libadwaita::Dialog {
    let toolbar = libadwaita::ToolbarView::new();
    toolbar.add_top_bar(&libadwaita::HeaderBar::new());
    toolbar.set_content(Some(page));
    let dialog = libadwaita::Dialog::builder()
        .title(task_name(use_case))
        .content_width(460)
        .content_height(420)
        .child(&toolbar)
        .build();
    if let Some(button) = button {
        button.add_css_class("suggested-action");
        button.add_css_class("pill");
        button.set_halign(gtk4::Align::Center);
        button.set_margin_top(8);
        button.set_margin_bottom(12);
        button.connect_clicked(glib::clone!(
            #[weak]
            dialog,
            move |_| {
                dialog.close();
            }
        ));
        toolbar.add_bottom_bar(&button);
    }
    row.connect_activated(glib::clone!(
        #[strong]
        dialog,
        move |row| dialog.present(Some(row))
    ));
    dialog
}

pub(super) fn task_name(task: &str) -> &str {
    match task {
        "language.summarize" => "Summarize text",
        "language.translate" => "Translate text",
        "language.rephrase" => "Rewrite text",
        "language.classify" => "Classify text",
        "language.extract" => "Extract structured data",
        "language.analyze" => "Analyze text",
        "language.embed" => "Create text embeddings",
        "speech.transcribe" => "Transcribe audio",
        "speech.translate" => "Translate speech",
        "vision.describe" => "Describe an image",
        "vision.detect" => "Find objects",
        "vision.segment" => "Isolate objects",
        "vision.depth" => "Estimate depth",
        "vision.ocr" => "Read text from images",
        other => other,
    }
}

fn current_task_detail(
    profile: &aileron_varlink::aileron_Models::ProfileInfo,
    catalog: &[aileron_varlink::aileron_Models::CatalogProfileInfo],
    use_case: &str,
) -> String {
    if profile.runtime_missing == Some(true) {
        return format!("{} · Runtime missing", profile.runtime_id);
    }
    catalog
        .iter()
        .find(|candidate| candidate.profile_id == profile.profile_id)
        .map(|candidate| compact_task_summary(candidate, use_case))
        .unwrap_or_else(|| {
            format!(
                "{} · {}",
                profile.runtime_id,
                super::installed_size(profile.size_bytes)
            )
        })
}

fn compact_task_summary(
    profile: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    use_case: &str,
) -> String {
    let mut parts = vec![profile.runtime_id.clone()];
    if let Some(score) = comparable_task_fit_score(profile, use_case).and_then(fit_score_label) {
        parts.push(format!("Fit {score}"));
    } else {
        parts.push(fit_label(&profile.fit_level, profile.recommended).to_string());
    }
    parts.push(if profile.disk_size_gb * 1024.0 >= 0.5 {
        format_size(profile.disk_size_gb)
    } else {
        "Size unknown".into()
    });
    parts.join(" · ")
}

fn better_action_hint(
    catalog: &[aileron_varlink::aileron_Models::CatalogProfileInfo],
    current_profile_id: &str,
    candidate: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    use_case: &str,
) -> String {
    let candidate_score = task_fit_score(candidate, use_case);
    let current_score = catalog
        .iter()
        .find(|profile| profile.profile_id == current_profile_id)
        .map(|profile| task_fit_score(profile, use_case))
        .unwrap_or_default();

    if candidate_score > 0.0 && current_score > 0.0 && candidate_score > current_score {
        if candidate_score - current_score < 1.0 {
            "Slightly higher task fit".into()
        } else {
            format!("Higher task fit: {current_score:.0} to {candidate_score:.0}")
        }
    } else if let Some(score) = fit_score_label(candidate_score) {
        format!("Better: fit {score}")
    } else {
        "Better available".to_string()
    }
}

fn better_candidate_tooltip(
    current: Option<&aileron_varlink::aileron_Models::ProfileInfo>,
    catalog: &[aileron_varlink::aileron_Models::CatalogProfileInfo],
    candidate: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    use_case: &str,
) -> String {
    let mut tooltip = String::new();
    if let Some(current) = current {
        tooltip.push_str("Current: ");
        tooltip.push_str(&installed_task_summary(current, catalog, use_case));
        tooltip.push('\n');
    }
    tooltip.push_str("Better: ");
    tooltip.push_str(&task_catalog_summary(candidate, use_case));
    if !candidate.recommendation_reason.trim().is_empty() {
        tooltip.push_str("\n\n");
        tooltip.push_str(&candidate.recommendation_reason);
    }
    tooltip
}

fn installed_task_summary(
    profile: &aileron_varlink::aileron_Models::ProfileInfo,
    catalog: &[aileron_varlink::aileron_Models::CatalogProfileInfo],
    use_case: &str,
) -> String {
    catalog
        .iter()
        .find(|candidate| candidate.profile_id == profile.profile_id)
        .map(|candidate| task_catalog_summary(candidate, use_case))
        .unwrap_or_else(|| format!("{} · {}", profile.profile_id, use_case_kind(use_case)))
}

fn task_catalog_summary(
    profile: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    use_case: &str,
) -> String {
    let status = if profile.installing {
        "Installing"
    } else {
        fit_label(&profile.fit_level, profile.recommended)
    };
    task_catalog_summary_with_status(profile, use_case, status)
}

fn task_catalog_summary_with_status(
    profile: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    use_case: &str,
    status: &str,
) -> String {
    format!(
        "{} ({})",
        profile.profile_id,
        task_catalog_metadata(profile, use_case, status)
    )
}

fn task_catalog_metadata(
    profile: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    use_case: &str,
    status: &str,
) -> String {
    let mut parts = vec![status.to_string()];
    if let Some(score) = fit_score_label(task_fit_score(profile, use_case)) {
        parts.push(format!("Fit {score}"));
    }
    parts.push(format_size(profile.disk_size_gb));
    parts.extend(task_memory_requirements(profile));
    parts.join(" · ")
}

fn task_memory_requirements(profile: &CatalogProfileInfo) -> Vec<String> {
    let mut parts = Vec::new();
    if let Some(memory) = task_memory_label(profile) {
        parts.push(memory);
    }
    if profile.min_vram_gb > 0.0 {
        parts.push(format!("{:.1} GB VRAM target", profile.min_vram_gb));
    }
    parts
}

fn task_memory_label(
    profile: &aileron_varlink::aileron_Models::CatalogProfileInfo,
) -> Option<String> {
    if profile.recommended_ram_gb > profile.min_ram_gb {
        Some(format!(
            "{:.1} GB min / {:.1} GB recommended RAM",
            profile.min_ram_gb, profile.recommended_ram_gb
        ))
    } else if profile.min_ram_gb > 0.0 {
        Some(format!("{:.1} GB RAM", profile.min_ram_gb))
    } else {
        None
    }
}

fn recommendation_button(
    candidate: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    profiles: &[aileron_varlink::aileron_Models::ProfileInfo],
    use_case: &str,
    lists: &ModelLists,
) -> Button {
    let installed_better = profiles
        .iter()
        .any(|installed| installed.profile_id == candidate.profile_id);
    if installed_better {
        let button = Button::with_label("Assign better");
        button.set_valign(gtk4::Align::Center);
        let profile_id = candidate.profile_id.clone();
        let use_case = use_case.to_string();
        let lists_for_assign = lists.clone();
        button.connect_clicked(move |btn| {
            let window = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
            assign_tasks(
                vec![(profile_id.clone(), use_case.clone())],
                lists_for_assign.clone(),
                window,
            );
        });
        button
    } else {
        install_profile_button(candidate, lists, "Install better")
    }
}

fn install_profile_button(
    candidate: &CatalogProfileInfo,
    lists: &ModelLists,
    label: &str,
) -> Button {
    let button = Button::with_label(if candidate.installing {
        "Installing…"
    } else {
        label
    });
    button.set_valign(gtk4::Align::Center);
    button.set_sensitive(!candidate.installing);
    let profile_id = candidate.profile_id.clone();
    let lists_for_install = lists.clone();
    button.connect_clicked(move |btn| {
        btn.set_sensitive(false);
        let window = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
        install_catalog_profile(profile_id.clone(), lists_for_install.clone(), window);
    });
    button
}

fn use_case_kind(use_case: &str) -> &'static str {
    if use_case.starts_with("language.") {
        "Text"
    } else if use_case.starts_with("speech.") {
        "Speech"
    } else if use_case.starts_with("vision.") {
        "Vision"
    } else {
        "Task"
    }
}

fn candidate_rank(
    profile: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    assigned: &HashSet<&str>,
    use_case: &str,
) -> (u8, bool, bool) {
    let overlaps = profile
        .use_cases
        .iter()
        .any(|use_case| assigned.contains(use_case.as_str()));
    let rank = if profile.recommended {
        0
    } else if matches!(use_case, "speech.transcribe" | "speech.translate")
        && profile.fit_level == "fits_minimum"
    {
        match profile.tier.as_str() {
            "balanced" => 1,
            "large" => 2,
            "small" => 3,
            _ => 4,
        }
    } else if profile.fit_level == "fits_minimum" {
        1
    } else if profile.fit_level == "too_large" {
        6
    } else {
        5
    };
    let prefer_text = matches!(
        use_case,
        "language.summarize" | "language.rephrase" | "language.extract" | "language.analyze"
    );
    let text_instruct = || {
        let name = profile.llmfit_model_id.to_ascii_lowercase();
        ["-instruct", "-chat", "-it"]
            .iter()
            .any(|suffix| name.ends_with(suffix))
            && !profile
                .capabilities
                .iter()
                .flatten()
                .any(|c| c == "vision" || c == "audio")
            && profile
                .use_cases
                .iter()
                .any(|task| task == "language.summarize")
    };
    (rank, prefer_text && !text_instruct(), overlaps)
}

fn best_missing_candidate<'a>(
    catalog: &'a [aileron_varlink::aileron_Models::CatalogProfileInfo],
    assigned: &HashSet<&str>,
    use_case: &str,
) -> Option<&'a aileron_varlink::aileron_Models::CatalogProfileInfo> {
    catalog
        .iter()
        .filter(|profile| profile.use_cases.iter().any(|uc| uc == use_case))
        .min_by(|a, b| compare_candidates(a, b, assigned, use_case))
}

fn better_catalog_candidate<'a>(
    catalog: &'a [aileron_varlink::aileron_Models::CatalogProfileInfo],
    assigned_profile_id: &str,
    use_case: &str,
) -> Option<&'a aileron_varlink::aileron_Models::CatalogProfileInfo> {
    let empty_assigned = HashSet::new();
    let current = catalog
        .iter()
        .find(|profile| profile.profile_id == assigned_profile_id)?;
    let current_score = comparable_task_fit_score(current, use_case)?;

    catalog
        .iter()
        .filter(|candidate| candidate.profile_id != assigned_profile_id)
        .filter(|candidate| {
            comparable_task_fit_score(candidate, use_case)
                .is_some_and(|score| score > current_score)
                && compare_candidates(candidate, current, &empty_assigned, use_case)
                    == std::cmp::Ordering::Less
        })
        .min_by(|a, b| compare_candidates(a, b, &empty_assigned, use_case))
}

fn comparable_task_fit_score(
    profile: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    use_case: &str,
) -> Option<f64> {
    if !profile.use_cases.iter().any(|uc| uc == use_case) {
        return None;
    }
    profile
        .use_case_fit_scores
        .iter()
        .find(|fit| fit.use_case == use_case)
        .map(|fit| fit.score)
        .filter(|score| score.is_finite() && *score > 0.0)
}

fn compare_candidates(
    a: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    b: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    assigned: &HashSet<&str>,
    use_case: &str,
) -> std::cmp::Ordering {
    candidate_rank(a, assigned, use_case)
        .cmp(&candidate_rank(b, assigned, use_case))
        .then_with(|| compare_fit_score(task_fit_score(a, use_case), task_fit_score(b, use_case)))
        .then_with(|| compare_asr_quality(a, b, use_case))
        .then_with(|| a.disk_size_gb.total_cmp(&b.disk_size_gb))
}

fn task_fit_score(
    profile: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    use_case: &str,
) -> f64 {
    profile
        .use_case_fit_scores
        .iter()
        .find(|fit| fit.use_case == use_case)
        .map(|fit| fit.score)
        .unwrap_or(profile.fit_score)
}

fn compare_fit_score(a: f64, b: f64) -> std::cmp::Ordering {
    if a > 0.0 && b > 0.0 {
        b.total_cmp(&a)
    } else {
        std::cmp::Ordering::Equal
    }
}

fn compare_asr_quality(
    a: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    b: &aileron_varlink::aileron_Models::CatalogProfileInfo,
    use_case: &str,
) -> std::cmp::Ordering {
    if matches!(use_case, "speech.transcribe" | "speech.translate") {
        asr_quality_rank(a).cmp(&asr_quality_rank(b))
    } else {
        std::cmp::Ordering::Equal
    }
}

fn asr_quality_rank(profile: &aileron_varlink::aileron_Models::CatalogProfileInfo) -> u8 {
    let id = profile.profile_id.as_str();
    if id.contains("large-v3-turbo") {
        0
    } else if id.contains("large-v3") {
        1
    } else if id.contains("medium") {
        2
    } else if id.contains("small") {
        3
    } else {
        4
    }
}

fn assign_tasks(
    assignments: Vec<(String, String)>,
    lists: ModelLists,
    window: Option<gtk4::Window>,
) {
    if assignments.is_empty() {
        return;
    }
    let task_count = assignments.len();
    lists.assignments.clone().submit(async move {
        let result = gio::spawn_blocking(move || {
            use aileron_varlink::aileron_Models::VarlinkClientInterface;
            let conn = aileron_ipc::client::connect()
                .map_err(|e| format!("Could not start assigning tasks: {e}"))?;
            let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
            let mut assigned = Vec::new();
            let mut failed = Vec::new();
            for (profile, task) in assignments {
                let name = task_name(&task).to_owned();
                match client.assign_use_case(profile, task).call() {
                    Ok(_) => assigned.push(name),
                    Err(e) => failed.push(format!("{name}: {e}")),
                }
            }
            if failed.is_empty() {
                return Ok(());
            }
            let mut message = format!("Could not assign:\n{}", failed.join("\n"));
            if !assigned.is_empty() {
                message.push_str(&format!("\n\nAssigned: {}", assigned.join(", ")));
            }
            Err(message)
        })
        .await
        .unwrap_or_else(|_| Err("Assignment task failed.".into()));
        refresh_model_page(&lists);
        match result {
            Ok(()) => {
                if let Some(overlay) = lists.toast_overlay() {
                    let message = if task_count == 1 {
                        "1 task assigned".into()
                    } else {
                        format!("{task_count} tasks assigned")
                    };
                    overlay.add_toast(libadwaita::Toast::new(&message));
                }
            }
            Err(reason) => show_message(window.as_ref(), "Assign failed", &reason),
        }
    });
}

fn reinstall_runtime_row(
    profile: &ProfileInfo,
    lists: &ModelLists,
    dialog: Option<&libadwaita::Dialog>,
) -> libadwaita::ButtonRow {
    let button = libadwaita::ButtonRow::builder()
        .title("Reinstall Runtime")
        .build();
    let id = profile.profile_id.clone();
    let lists = lists.clone();
    let dialog = dialog.map(|d| d.downgrade());
    button.connect_activated(move |button| {
        let window = button.root().and_downcast();
        button.set_sensitive(false);
        button.set_title("Reinstalling Runtime…");
        if let Some(dialog) = dialog.as_ref().and_then(|d| d.upgrade()) {
            dialog.close();
        }
        let id = id.clone();
        run_profile_install(
            None,
            lists.clone(),
            window,
            "Runtime reinstalled",
            move || {
                use aileron_varlink::aileron_Models::VarlinkClientInterface;
                let conn = aileron_ipc::client::connect().map_err(|e| e.to_string())?;
                let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
                client
                    .reinstall_runtime(id)
                    .call()
                    .map_err(|e| e.to_string())?;
                Ok((Vec::new(), Vec::new()))
            },
        );
    });
    button
}

fn refresh_model_list(lists: &ModelLists) {
    let groups = &lists.profiles;
    while let Some(child) = groups.first_child() {
        groups.remove(&child);
    }

    use aileron_varlink::aileron_Models::VarlinkClientInterface;
    let conn = match aileron_ipc::client::connect() {
        Ok(c) => c,
        Err(e) => {
            let row = ActionRow::new();
            row.set_title(&format!("Error: {e}"));
            let group = PreferencesGroup::new();
            group.add(&row);
            groups.append(&group);
            return;
        }
    };

    let mut client = aileron_varlink::aileron_Models::VarlinkClient::new(conn);
    match client.list().call() {
        Ok(mut reply) => {
            if reply.profiles.is_empty() {
                let empty = libadwaita::StatusPage::builder()
                    .icon_name("drive-harddisk-symbolic")
                    .title("No Installed Profiles")
                    .description("Choose a profile from the library or add one from a URL.")
                    .build();
                empty.add_css_class("compact");
                groups.append(&empty);
                return;
            }
            reply
                .profiles
                .sort_by(|a, b| a.profile_id.cmp(&b.profile_id));
            let assigned = PreferencesGroup::builder()
                .title("Assigned to Tasks")
                .build();
            let unassigned = PreferencesGroup::builder().title("Not Assigned").build();
            for model in &reply.profiles {
                let row = libadwaita::ExpanderRow::new();
                row.set_use_markup(false);
                row.set_title(&model.profile_id);
                let mut summary = Vec::new();
                if model.runtime_missing == Some(true) {
                    summary.push("Runtime missing".into());
                    row.add_row(&reinstall_runtime_row(model, lists, None));
                } else if let Some(task) = model.assigned_use_cases.first() {
                    summary.push(profile_availability(task));
                }
                summary.extend([
                    model_kind(&model.runtime_id, &model.use_cases).to_string(),
                    source_label(&model.source).to_string(),
                ]);
                if !model.assigned_use_cases.is_empty() {
                    summary.push(assignment_count(&model.assigned_use_cases));
                }
                row.set_subtitle(&summary.join(" · "));
                if model.size_bytes > 0 {
                    let size = Label::new(Some(&super::installed_size(model.size_bytes)));
                    size.add_css_class("numeric");
                    row.add_suffix(&size);
                }

                let details_btn = libadwaita::ButtonRow::builder()
                    .title("Profile Details")
                    .build();
                let details = profile_details(model);
                details_btn.connect_activated(move |btn| {
                    let window = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
                    show_profile_details(window.as_ref(), &details);
                });
                row.add_row(&details_btn);
                if model.can_check_updates == Some(true) {
                    row.add_row(&model_update_row(
                        model.profile_id.clone(),
                        model.installed_at.clone(),
                        lists.clone(),
                    ));
                }

                let assign_btn = libadwaita::ButtonRow::builder()
                    .title("Assign Tasks…")
                    .build();
                let profile_id_assign = model.profile_id.clone();
                let supported_use_cases = model.use_cases.clone();
                let current_use_cases = model.assigned_use_cases.clone();
                let lists_assign = lists.clone();
                assign_btn.connect_activated(move |btn| {
                    let dialog = AlertDialog::builder()
                        .heading("Assign Tasks")
                        .body(format!("Choose tasks to assign to {profile_id_assign}. Unselected tasks keep their current assignments."))
                        .build();
                    dialog.add_response("cancel", "Cancel");
                    dialog.add_response("assign", "Assign");
                    dialog.set_response_appearance(
                        "assign",
                        libadwaita::ResponseAppearance::Suggested,
                    );
                    dialog.set_default_response(Some("assign"));
                    dialog.set_close_response("cancel");

                    let vbox = Box::new(Orientation::Vertical, 4);
                    vbox.set_margin_top(12);
                    let checkboxes: Vec<(CheckButton, String)> = supported_use_cases
                        .iter()
                        .map(|uc| {
                            let name = task_name(uc);
                            let cb = if current_use_cases.contains(uc) {
                                CheckButton::with_label(&format!("{name} (currently used)"))
                            } else {
                                CheckButton::with_label(name)
                            };
                            vbox.append(&cb);
                            (cb, uc.clone())
                        })
                        .collect();
                    dialog.set_extra_child(Some(&vbox));

                    let profile_id2 = profile_id_assign.clone();
                    let lists2 = lists_assign.clone();
                    dialog.connect_response(None, move |_, response| {
                        if response != "assign" {
                            return;
                        }
                        let selected = checkboxes
                            .iter()
                            .filter(|(cb, _)| cb.is_active())
                            .map(|(_, uc)| (profile_id2.clone(), uc.clone()))
                            .collect();
                        let window = lists2.profiles.root().and_downcast::<gtk4::Window>();
                        assign_tasks(selected, lists2.clone(), window);
                    });

                    if let Some(window) = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok())
                    {
                        dialog.present(Some(&window));
                    }
                });
                row.add_row(&assign_btn);

                let delete_btn = libadwaita::ButtonRow::builder()
                    .title("Delete Profile…")
                    .build();
                delete_btn.add_css_class("destructive-action");
                delete_btn.set_sensitive(model.source != "system");
                if model.source == "system" {
                    delete_btn.set_tooltip_text(Some(
                        "System-backed profiles are managed by distro packages.",
                    ));
                }
                let profile_id = model.profile_id.clone();
                let lists_ref = lists.clone();
                delete_btn.connect_activated(move |btn| {
                    let window = btn.root().and_then(|r| r.downcast::<gtk4::Window>().ok());
                    confirm_delete_profile(profile_id.clone(), lists_ref.clone(), window);
                });
                row.add_row(&delete_btn);
                if model.assigned_use_cases.is_empty() {
                    unassigned.add(&row);
                } else {
                    assigned.add(&row);
                }
            }
            if reply
                .profiles
                .iter()
                .any(|p| !p.assigned_use_cases.is_empty())
            {
                groups.append(&assigned);
            }
            if reply
                .profiles
                .iter()
                .any(|p| p.assigned_use_cases.is_empty())
            {
                groups.append(&unassigned);
            }
        }
        Err(e) => {
            let row = ActionRow::new();
            row.set_title("Error listing profiles");
            row.set_subtitle(&format!(
                "{e}. If aileron-daemon is already running, restart it so its Varlink API matches this UI."
            ));
            let group = PreferencesGroup::new();
            group.add(&row);
            groups.append(&group);
        }
    }
}

fn confirm_delete_profile(profile_id: String, lists: ModelLists, window: Option<gtk4::Window>) {
    let dialog = AlertDialog::builder()
        .heading("Delete profile?")
        .body("This removes the installed profile and any model files in your user store that are no longer in use.")
        .build();
    dialog.add_response("cancel", "Cancel");
    dialog.add_response("delete", "Delete");
    dialog.set_response_appearance("delete", libadwaita::ResponseAppearance::Destructive);
    dialog.set_close_response("cancel");

    let window_for_response = window.clone();
    dialog.connect_response(None, move |_, response| {
        if response == "delete" {
            delete_profile(
                profile_id.clone(),
                false,
                lists.clone(),
                window_for_response.clone(),
            );
        }
    });
    dialog.present(window.as_ref());
}

fn show_pull_result_dialog(
    window: Option<&gtk4::Window>,
    auto_assigned: Vec<String>,
    conflicts: Vec<aileron_varlink::aileron_Models::UseCaseConflict>,
    lists: ModelLists,
) {
    if conflicts.is_empty() {
        return;
    }

    let dialog = AlertDialog::builder()
        .heading("Reassign tasks?")
        .body("Some tasks are already assigned to another profile. Choose whether to keep the current assignments or move them to the newly installed profile.")
        .build();
    dialog.add_response("keep", "Keep current assignments");
    dialog.add_response("reassign", "Reassign tasks");
    dialog.set_response_appearance("reassign", libadwaita::ResponseAppearance::Suggested);
    dialog.set_default_response(Some("keep"));
    dialog.set_close_response("keep");

    let vbox = Box::new(Orientation::Vertical, 12);
    vbox.set_margin_top(12);
    vbox.set_margin_bottom(6);

    if !auto_assigned.is_empty() {
        let assigned_group = PreferencesGroup::new();
        assigned_group.set_title("Assigned automatically");
        assigned_group.set_description(Some(
            "These tasks were assigned to the installed profile and need no action.",
        ));
        for use_case in &auto_assigned {
            let row = ActionRow::new();
            row.set_title(use_case);
            assigned_group.add(&row);
        }
        vbox.append(&assigned_group);
    }

    let conflict_group = PreferencesGroup::new();
    conflict_group.set_title("Needs review");
    for c in &conflicts {
        let row = ActionRow::new();
        row.set_title(&c.use_case);
        row.set_subtitle(&format!(
            "Current: {} · New: {}",
            c.current_profile, c.new_profile
        ));
        conflict_group.add(&row);
    }
    vbox.append(&conflict_group);
    dialog.set_extra_child(Some(&vbox));

    let parent = window.cloned();
    dialog.connect_response(None, move |_, response| {
        if response != "reassign" {
            return;
        }
        let assignments = conflicts
            .iter()
            .map(|c| (c.new_profile.clone(), c.use_case.clone()))
            .collect();
        assign_tasks(assignments, lists.clone(), parent.clone());
    });

    dialog.present(window);
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::TestCase;
    use hegel::generators as gs;

    #[test]
    fn later_assignments_wait_for_an_unfinished_batch() {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let queue = OperationQueue::default();
                let (release, waiting) = relm4::channel();
                let applied = Rc::new(RefCell::new(Vec::new()));
                let first = applied.clone();
                queue.submit(async move {
                    waiting.recv().await.unwrap();
                    first.borrow_mut().push("first");
                });
                for profile in ["second", "third"] {
                    let applied = applied.clone();
                    queue.submit(async move { applied.borrow_mut().push(profile) });
                }
                while context.iteration(false) {}
                assert!(applied.borrow().is_empty());
                release.emit(());
                while context.iteration(false) {}
                assert_eq!(*applied.borrow(), ["first", "second", "third"]);
            })
            .unwrap();
    }

    #[test]
    fn incomplete_install_stream_is_not_a_success() {
        let progress = Ok((false, Vec::new(), Vec::new()));
        assert!(completed_install([progress].into_iter()).is_err());
        assert!(completed_install(std::iter::empty()).is_err());
        let done = Ok((true, vec!["language.summarize".into()], Vec::new()));
        assert_eq!(
            completed_install([done].into_iter()).unwrap().0,
            ["language.summarize"]
        );
    }

    #[test]
    fn formats_install_failed_reason() {
        let message = install_error_message(
            "aileron.Models.InstallFailed: Some(InstallFailed_Args { profile_id: \"x\", reason: \"local runtime image is not built: localhost/example:cpu\", })",
        );

        assert!(message.contains("The required local runtime image is missing"));
        assert!(message.contains("localhost/example:cpu"));
        assert!(!message.contains("InstallFailed_Args"));
    }

    #[hegel::test]
    fn extracts_generated_varlink_reason(tc: TestCase) {
        let reason = tc.draw(gs::sampled_from(vec![
            "install cancelled".to_string(),
            "local runtime image is not built: localhost/example:cpu".to_string(),
            "runtime image download already running".to_string(),
        ]));
        let message = format!(
            "aileron.Models.InstallFailed: Some(InstallFailed_Args {{ profile_id: \"x\", reason: \"{reason}\", }})"
        );

        assert_eq!(extract_varlink_reason(&message), Some(reason.as_str()));
    }

    #[test]
    fn writing_tasks_prefer_text_instruction_models_within_a_fit_level() {
        let task = "language.summarize";
        let mut text = catalog_profile("text", "balanced", 2.0);
        text.llmfit_model_id = "Qwen/Qwen2.5-3B-Instruct".into();
        text.use_cases = vec![task.into()];
        text.fit_score = 82.0;
        let mut ocr = text.clone();
        ocr.profile_id = "ocr".into();
        ocr.capabilities = Some(vec!["vision".into()]);
        ocr.fit_score = 85.0;
        let catalog = [ocr, text];
        assert_eq!(
            best_missing_candidate(&catalog, &HashSet::new(), task)
                .unwrap()
                .profile_id,
            "text"
        );
    }

    #[test]
    fn missing_task_prefers_a_fit_even_when_another_task_is_assigned() {
        let task = "language.summarize";
        let mut fitting = catalog_profile("fits", "balanced", 3.0);
        fitting.use_cases = vec![task.into(), "language.analyze".into()];
        let mut unknown = catalog_profile("unknown", "balanced", 1.0);
        unknown.use_cases = vec![task.into()];
        unknown.fit_level = "unknown".into();
        let mut large = unknown.clone();
        large.fit_level = "too_large".into();
        large.profile_id = "large".into();
        let catalog = [large, unknown, fitting];
        let assigned = HashSet::from(["language.analyze"]);
        assert_eq!(
            best_missing_candidate(&catalog, &assigned, task)
                .unwrap()
                .profile_id,
            "fits"
        );
        assert_eq!(
            best_missing_candidate(&catalog[..2], &assigned, task)
                .unwrap()
                .profile_id,
            "unknown"
        );
    }

    #[test]
    fn asr_recommendation_prefers_large_v3_turbo_over_smaller_medium() {
        let assigned = HashSet::new();
        let turbo = catalog_profile("whisper-large-v3-turbo-q5-0", "balanced", 0.54);
        let medium = catalog_profile("whisper-medium-q5-0", "balanced", 0.50);

        assert_eq!(
            compare_candidates(&turbo, &medium, &assigned, "speech.transcribe"),
            std::cmp::Ordering::Less
        );
    }

    #[test]
    fn fit_score_label_is_neutral() {
        assert_eq!(fit_score_label(86.2).as_deref(), Some("86/100"));
        assert_eq!(fit_score_label(0.0), None);
    }

    #[test]
    fn recommendation_separates_model_name_and_download_size() {
        let mut profile = catalog_profile("local-model", "small", 2.1);
        assert_eq!(recommendation_name(&profile), "local-model");
        profile.llmfit_model_id = "microsoft/phi-3-mini-4k-instruct".into();
        assert_eq!(recommendation_name(&profile), "Phi 3 Mini 4K Instruct");
        assert_eq!(install_label(&profile), "Install (2.1 GiB)");
        profile.disk_size_gb = 0.0;
        assert_eq!(install_label(&profile), "Install");
        profile.installing = true;
        assert_eq!(install_label(&profile), "Installing…");
    }

    #[test]
    fn task_catalog_metadata_includes_llmfit_fit_and_memory() {
        let mut profile = catalog_profile("tinyllama-1.1b-f16", "small", 2.05);
        profile.llmfit_model_id = "TinyLlama/TinyLlama-1.1B-Chat-v1.0".to_string();
        profile.fit_score = 50.0;
        profile.min_ram_gb = 1.0;
        profile.recommended_ram_gb = 2.0;
        profile.min_vram_gb = 0.6;
        profile.use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
            use_case: "language.summarize".to_string(),
            score: 73.2,
        }];

        assert_eq!(
            task_catalog_metadata(&profile, "language.summarize", "Recommended"),
            "Recommended · Fit 73/100 · 2.0 GiB · 1.0 GB min / 2.0 GB recommended RAM · 0.6 GB VRAM target"
        );
    }

    #[test]
    fn installed_task_summary_uses_current_catalog_fit_metadata() {
        let installed = installed_profile("gemma-4-e4b-it-q4-k-xl");
        let mut catalog = catalog_profile("gemma-4-e4b-it-q4-k-xl", "balanced", 4.85);
        catalog.fit_level = "unknown".to_string();
        catalog.llmfit_model_id = "unsloth/gemma-4-E4B-it-qat-GGUF".to_string();
        catalog.min_ram_gb = 0.0;
        catalog.recommended_ram_gb = 0.0;

        assert_eq!(
            installed_task_summary(&installed, &[catalog], "language.summarize"),
            "gemma-4-e4b-it-q4-k-xl (Unknown fit · 4.8 GiB)"
        );
    }

    #[test]
    fn installed_task_summary_falls_back_for_ad_hoc_profiles() {
        let installed = installed_profile("local-profile");

        assert_eq!(
            installed_task_summary(&installed, &[], "vision.describe"),
            "local-profile · Vision"
        );
    }

    #[test]
    fn compact_task_summary_keeps_task_rows_scannable() {
        let mut profile = catalog_profile("gemma-4-e4b-it-q4-k-xl", "balanced", 4.85);
        profile.use_cases = vec!["language.summarize".into()];
        profile.fit_score = 70.0;
        profile.use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
            use_case: "language.summarize".to_string(),
            score: 72.0,
        }];

        assert_eq!(
            compact_task_summary(&profile, "language.summarize"),
            format!("{} · Fit 72/100 · 4.8 GiB", profile.runtime_id)
        );
    }

    #[test]
    fn better_action_hint_shows_score_delta() {
        let mut current = catalog_profile("current", "balanced", 2.0);
        current.fit_score = 70.0;
        let mut better = catalog_profile("better", "balanced", 2.0);
        better.fit_score = 79.0;

        assert_eq!(
            better_action_hint(&[current], "current", &better, "language.summarize"),
            "Higher task fit: 70 to 79"
        );
    }

    #[hegel::test]
    fn fit_score_label_matches_generated_positive_rule(tc: TestCase) {
        let tenths = tc.draw(gs::integers::<i64>().min_value(-1000).max_value(1000));
        let score = tenths as f64 / 10.0;

        assert_eq!(
            fit_score_label(score),
            (score > 0.0).then(|| format!("{score:.0}/100"))
        );
    }

    #[test]
    fn formats_small_profile_sizes_as_mb() {
        assert_eq!(format_size(0.0177), "18 MiB");
        assert_eq!(format_size(1.88), "1.9 GiB");
    }

    #[test]
    fn formats_installed_profile_sizes_from_bytes() {
        assert_eq!(crate::pages::installed_size(0), "unknown size");
        assert_eq!(crate::pages::installed_size(512), "512 B");
        assert_eq!(crate::pages::installed_size(18 * 1024 * 1024), "18.9 MB");
        assert_eq!(
            crate::pages::installed_size(2 * 1024 * 1024 * 1024),
            "2.1 GB"
        );
    }

    #[test]
    fn model_kind_uses_declared_use_cases_for_combined_runtime() {
        assert_eq!(
            model_kind("llm-vision-whisper", &["language.summarize".to_string()]),
            "Text"
        );
        assert_eq!(
            model_kind("llm-vision-whisper", &["speech.transcribe".to_string()]),
            "Speech"
        );
        assert_eq!(
            model_kind(
                "llm-vision-whisper",
                &[
                    "language.summarize".to_string(),
                    "vision.describe".to_string(),
                ],
            ),
            "Vision"
        );
    }

    #[test]
    fn library_filter_matches_each_profile_type() {
        let mut profile = catalog_profile("profile", "balanced", 1.0);

        profile.use_cases = vec!["language.summarize".to_string()];
        assert!(library_profile_matches(
            &profile,
            LibraryTypeFilter::Text,
            ""
        ));

        profile.use_cases = vec!["speech.transcribe".to_string()];
        assert!(library_profile_matches(
            &profile,
            LibraryTypeFilter::Speech,
            ""
        ));

        profile.use_cases = vec![
            "language.summarize".to_string(),
            "vision.describe".to_string(),
        ];
        assert!(library_profile_matches(
            &profile,
            LibraryTypeFilter::Vision,
            ""
        ));

        profile.runtime_id = "custom-runtime".to_string();
        profile.use_cases.clear();
        assert!(library_profile_matches(
            &profile,
            LibraryTypeFilter::Runtime,
            ""
        ));
        assert!(library_profile_matches(
            &profile,
            LibraryTypeFilter::All,
            ""
        ));
    }

    #[test]
    fn library_search_matches_names_and_metadata_case_insensitively() {
        let mut profile = catalog_profile("acme-profile", "balanced", 1.0);
        profile.model_id = "Model-One".to_string();
        profile.llmfit_model_id = "Canonical/Model-One".to_string();
        profile.llmfit_provider = Some("Example Labs".to_string());
        profile.runtime_id = "custom-runtime".to_string();
        profile.capabilities = Some(vec!["Tool_Use".to_string()]);
        profile.supported_languages = Some(vec!["Finnish".to_string()]);
        profile.use_cases = vec!["language.translate".to_string()];

        for query in [
            "ACME",
            "model-one",
            "canonical/model-one",
            "example labs",
            "CUSTOM-RUNTIME",
            "tool_use",
            "FINNISH",
            "LANGUAGE.TRANSLATE",
        ] {
            assert!(
                library_profile_matches(&profile, LibraryTypeFilter::All, query),
                "query {query:?} should match"
            );
        }
    }

    #[test]
    fn library_filter_combines_type_and_trimmed_text_query() {
        let mut profile = catalog_profile("caption-model", "balanced", 1.0);
        profile.use_cases = vec!["vision.describe".to_string()];

        assert!(library_profile_matches(
            &profile,
            LibraryTypeFilter::Vision,
            "  CAPTION  "
        ));
        assert!(!library_profile_matches(
            &profile,
            LibraryTypeFilter::Text,
            "caption"
        ));
        assert!(!library_profile_matches(
            &profile,
            LibraryTypeFilter::Vision,
            "transcribe"
        ));
        assert!(library_profile_matches(
            &profile,
            LibraryTypeFilter::Vision,
            "   "
        ));
    }

    #[hegel::test]
    fn assignment_count_matches_generated_count(tc: TestCase) {
        let count = tc.draw(gs::integers::<usize>().max_value(5));
        let use_cases = (0..count)
            .map(|index| format!("language.generated.{index}"))
            .collect::<Vec<_>>();

        assert_eq!(
            assignment_count(&use_cases),
            match count {
                0 => "Unassigned".to_string(),
                1 => "1 task".to_string(),
                count => format!("{count} tasks"),
            }
        );
    }

    #[hegel::test]
    fn join_or_none_matches_generated_values(tc: TestCase) {
        let values = tc.draw(
            gs::vecs(gs::sampled_from(vec![
                "language.summarize".to_string(),
                "speech.transcribe".to_string(),
                "vision.describe".to_string(),
            ]))
            .max_size(4),
        );

        assert_eq!(
            join_or_none(&values),
            if values.is_empty() {
                "none".to_string()
            } else {
                values.join(", ")
            }
        );
    }

    #[hegel::test]
    fn formats_generated_non_positive_profile_sizes_as_unknown(tc: TestCase) {
        let bytes = tc.draw(gs::integers::<i64>().max_value(0));

        assert_eq!(crate::pages::installed_size(bytes), "unknown size");
    }

    #[test]
    fn readiness_sort_key_bubbles_non_ready_tasks() {
        assert!(readiness_sort_key("Missing") < readiness_sort_key("Ready"));
        assert!(readiness_sort_key("Installed") < readiness_sort_key("Ready"));
        assert!(readiness_sort_key("Installing") < readiness_sort_key("Ready"));
        assert_eq!(readiness_sort_key("Ready"), 1);
    }

    #[test]
    fn recommendation_uses_task_specific_fit_score() {
        let assigned = HashSet::new();
        let mut chat_better = catalog_profile("chat-better", "balanced", 2.0);
        chat_better.recommended = true;
        chat_better.fit_level = "recommended".to_string();
        chat_better.fit_score = 50.0;
        chat_better.use_cases = vec![
            "language.summarize".to_string(),
            "language.analyze".to_string(),
        ];
        chat_better.use_case_fit_scores = vec![
            aileron_varlink::aileron_Models::UseCaseFitScore {
                use_case: "language.summarize".to_string(),
                score: 90.0,
            },
            aileron_varlink::aileron_Models::UseCaseFitScore {
                use_case: "language.analyze".to_string(),
                score: 60.0,
            },
        ];

        let mut reasoning_better = catalog_profile("reasoning-better", "balanced", 2.0);
        reasoning_better.recommended = true;
        reasoning_better.fit_level = "recommended".to_string();
        reasoning_better.fit_score = 50.0;
        reasoning_better.use_cases = vec![
            "language.summarize".to_string(),
            "language.analyze".to_string(),
        ];
        reasoning_better.use_case_fit_scores = vec![
            aileron_varlink::aileron_Models::UseCaseFitScore {
                use_case: "language.summarize".to_string(),
                score: 70.0,
            },
            aileron_varlink::aileron_Models::UseCaseFitScore {
                use_case: "language.analyze".to_string(),
                score: 95.0,
            },
        ];

        assert_eq!(
            compare_candidates(
                &chat_better,
                &reasoning_better,
                &assigned,
                "language.summarize"
            ),
            std::cmp::Ordering::Less
        );
        assert_eq!(
            compare_candidates(
                &chat_better,
                &reasoning_better,
                &assigned,
                "language.analyze"
            ),
            std::cmp::Ordering::Greater
        );
    }

    #[test]
    fn ready_task_can_surface_better_catalog_candidate() {
        let mut current = catalog_profile("current", "balanced", 2.0);
        current.recommended = true;
        current.fit_level = "recommended".to_string();
        current.fit_score = 70.0;
        current.use_cases = vec!["language.summarize".to_string()];
        current.use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
            use_case: "language.summarize".to_string(),
            score: 70.0,
        }];

        let mut better = catalog_profile("better", "balanced", 5.0);
        better.recommended = true;
        better.fit_level = "recommended".to_string();
        better.fit_score = 90.0;
        better.use_cases = vec!["language.summarize".to_string()];
        better.use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
            use_case: "language.summarize".to_string(),
            score: 90.0,
        }];

        let catalog = vec![current, better];

        assert_eq!(
            better_catalog_candidate(&catalog, "current", "language.summarize")
                .map(|profile| profile.profile_id.as_str()),
            Some("better")
        );
    }

    #[test]
    fn installed_unassigned_task_can_still_surface_better_candidate() {
        let mut installed = catalog_profile("installed", "balanced", 2.0);
        installed.recommended = true;
        installed.fit_level = "recommended".to_string();
        installed.fit_score = 60.0;
        installed.use_cases = vec!["language.summarize".to_string()];
        installed.use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
            use_case: "language.summarize".to_string(),
            score: 60.0,
        }];

        let mut better = catalog_profile("better", "balanced", 5.0);
        better.recommended = true;
        better.fit_level = "recommended".to_string();
        better.fit_score = 90.0;
        better.use_cases = vec!["language.summarize".to_string()];

        better.use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
            use_case: "language.summarize".to_string(),
            score: 90.0,
        }];

        let catalog = vec![installed, better];

        assert_eq!(
            better_catalog_candidate(&catalog, "installed", "language.summarize")
                .map(|profile| profile.profile_id.as_str()),
            Some("better")
        );
    }

    #[test]
    fn better_candidate_requires_comparable_task_scores() {
        let mut current = catalog_profile("depth-current", "balanced", 2.0);
        current.use_cases = vec!["vision.depth".to_string()];
        let mut alternative = catalog_profile("depth-alternative", "balanced", 1.0);
        alternative.use_cases = current.use_cases.clone();

        let mut catalog = vec![current, alternative];
        assert!(better_catalog_candidate(&catalog, "depth-current", "vision.depth").is_none());

        catalog[1].recommended = true;
        catalog[1].fit_level = "recommended".to_string();
        assert!(better_catalog_candidate(&catalog, "depth-current", "vision.depth").is_none());

        catalog[1].use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
            use_case: "vision.depth".to_string(),
            score: 90.0,
        }];
        assert!(better_catalog_candidate(&catalog, "depth-current", "vision.depth").is_none());
    }

    #[test]
    fn better_candidate_requires_current_catalog_entry() {
        let mut alternative = catalog_profile("depth-alternative", "balanced", 1.0);
        alternative.use_cases = vec!["vision.depth".to_string()];
        assert!(better_catalog_candidate(&[alternative], "local-depth", "vision.depth").is_none());
    }

    #[test]
    fn better_candidate_ignores_overall_and_other_task_scores() {
        let mut current = catalog_profile("current", "balanced", 2.0);
        current.use_cases = vec!["vision.depth".to_string()];
        current.fit_score = 60.0;
        let mut alternative = current.clone();
        alternative.profile_id = "alternative".to_string();
        alternative.fit_score = 90.0;
        alternative.use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
            use_case: "vision.detect".to_string(),
            score: 90.0,
        }];
        assert!(
            better_catalog_candidate(&[current, alternative], "current", "vision.depth").is_none()
        );
    }

    #[test]
    fn better_candidate_requires_valid_strictly_higher_scores() {
        for (current_score, alternative_score) in [
            (70.0, 70.0),
            (70.0, 60.0),
            (0.0, 90.0),
            (70.0, 0.0),
            (-1.0, 90.0),
            (70.0, -1.0),
            (f64::NAN, 90.0),
            (70.0, f64::NAN),
            (f64::INFINITY, 90.0),
            (70.0, f64::INFINITY),
        ] {
            let mut current = catalog_profile("current", "balanced", 2.0);
            current.use_cases = vec!["vision.depth".to_string()];
            current.use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
                use_case: "vision.depth".to_string(),
                score: current_score,
            }];
            let mut alternative = current.clone();
            alternative.profile_id = "alternative".to_string();
            alternative.disk_size_gb = 1.0;
            alternative.recommended = true;
            alternative.use_case_fit_scores[0].score = alternative_score;
            assert!(
                better_catalog_candidate(&[current, alternative], "current", "vision.depth")
                    .is_none(),
                "scores {current_score} and {alternative_score} should not imply an improvement"
            );
        }
    }

    #[test]
    fn better_candidate_skips_unscored_library_favorite() {
        let mut current = catalog_profile("current", "balanced", 2.0);
        current.use_cases = vec!["vision.depth".to_string()];
        current.use_case_fit_scores = vec![aileron_varlink::aileron_Models::UseCaseFitScore {
            use_case: "vision.depth".to_string(),
            score: 60.0,
        }];
        let mut better = current.clone();
        better.profile_id = "better".to_string();
        better.use_case_fit_scores[0].score = 90.0;
        let mut unscored = current.clone();
        unscored.profile_id = "unscored".to_string();
        unscored.recommended = true;
        unscored.use_case_fit_scores.clear();
        let catalog = vec![current, unscored, better];
        assert_eq!(
            better_catalog_candidate(&catalog, "current", "vision.depth")
                .map(|profile| profile.profile_id.as_str()),
            Some("better")
        );
    }

    #[test]
    fn assigned_task_offers_compatible_profiles_without_a_better_score() {
        let task = "language.summarize";
        let profiles = [installed_profile("current"), installed_profile("other")];
        let mut catalog = ["current", "other", "unscored", "available", "unrelated"]
            .map(|id| catalog_profile(id, "small", 1.0));
        for profile in &mut catalog[..4] {
            profile.use_cases = vec![task.into()];
        }
        catalog[2].disk_size_gb = 0.00018;
        assert!(compact_task_summary(&catalog[2], task).contains("Size unknown"));
        catalog[3].fit_score = 55.0;
        assert!(better_catalog_candidate(&catalog, "current", task).is_none());
        let (installed, available) = task_alternatives(task, "current", &profiles, &catalog);
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0].profile_id, "other");
        assert_eq!(available, [3, 2]);
    }

    fn catalog_profile(
        profile_id: &str,
        tier: &str,
        disk_size_gb: f64,
    ) -> aileron_varlink::aileron_Models::CatalogProfileInfo {
        aileron_varlink::aileron_Models::CatalogProfileInfo {
            profile_id: profile_id.to_string(),
            model_id: profile_id.to_string(),
            llmfit_model_id: String::new(),
            llmfit_provider: Some(String::new()),
            parameter_count: Some(String::new()),
            quantization: Some(String::new()),
            context_length: Some(0),
            release_date: Some(String::new()),
            capabilities: Some(Vec::new()),
            supported_languages: Some(Vec::new()),
            spdx_license: Some(String::new()),
            runtime_id: "llm-vision-whisper".to_string(),
            tier: tier.to_string(),
            disk_size_gb,
            min_ram_gb: 1.0,
            recommended_ram_gb: 1.0,
            min_vram_gb: 0.0,
            fit_score: 0.0,
            use_case_fit_scores: Vec::new(),
            fit_level: "fits_minimum".to_string(),
            run_mode: Some(String::new()),
            inference_runtime: Some(String::new()),
            memory_required_gb: Some(0.0),
            memory_available_gb: Some(0.0),
            utilization_pct: Some(0.0),
            estimated_tps: Some(0.0),
            best_quant: Some(String::new()),
            effective_context_length: Some(0),
            fit_notes: Some(Vec::new()),
            score_components: Some(aileron_varlink::aileron_Models::FitScoreComponents {
                quality: 0.0,
                speed: 0.0,
                fit: 0.0,
                context: 0.0,
            }),
            recommended: false,
            installing: false,
            recommendation_reason: String::new(),
            use_cases: vec!["speech.transcribe".to_string()],
            specializations: Some(Vec::new()),
        }
    }

    pub(super) fn installed_profile(
        profile_id: &str,
    ) -> aileron_varlink::aileron_Models::ProfileInfo {
        aileron_varlink::aileron_Models::ProfileInfo {
            can_check_updates: None,
            can_recover_source: None,
            runtime_missing: None,
            installed_candidate_variants: None,
            profile_id: profile_id.to_string(),
            model_id: profile_id.to_string(),
            runtime_id: "llm-vision-whisper".to_string(),
            artifact_path: "/tmp/model".to_string(),
            use_cases: vec!["language.summarize".to_string()],
            specializations: Some(Vec::new()),
            runtime_images: Vec::new(),
            assigned_use_cases: vec!["language.summarize".to_string()],
            installed_at: String::new(),
            size_bytes: 0,
            source: "user".to_string(),
        }
    }
}
