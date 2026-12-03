use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aileron_varlink::{SUPPORTED_USE_CASES, inference, models};
use gio::{DBusCallFlags, DBusNodeInfo, glib};
use glib::variant::ToVariant;

pub const MANAGER_APP_ID: &str = "io.github.razzeee.aileron";

const TIMEOUT: Duration = Duration::from_secs(3);
const DESKTOP_PORTAL: &str = "org.freedesktop.portal.Desktop";
const PORTALS: [&str; 3] = ["Language1", "SpokenLanguage1", "Vision1"];

pub struct Report {
    pub text: String,
    pub needs_attention: bool,
}

impl Report {
    fn new() -> Self {
        Self {
            text: format!("Aileron {} local diagnostics\n", env!("CARGO_PKG_VERSION")),
            needs_attention: false,
        }
    }

    fn line(&mut self, message: &str) {
        writeln!(self.text, "{message}").unwrap();
    }

    fn problem(&mut self, message: &str, fix: &str) {
        self.needs_attention = true;
        writeln!(self.text, "{message}\n  Fix: {fix}").unwrap();
    }
}

/// Only fixed check labels, public task names and counts belong in the shared report.
pub fn doctor() -> Report {
    let mut report = Report::new();
    check_portal(&mut report);
    check_local_oci_tools(&mut report);
    check_daemon(&mut report);
    report
}

fn check_portal(report: &mut Report) {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
        report.problem(
            "Desktop portal: session bus unreachable; model interfaces not checked.",
            "Run the check inside the same graphical login as the app.",
        );
        report.line("Permission prompt helper: portal PATH not checked (no session bus).");
        return;
    };
    let reply = bus.call_sync(
        Some(DESKTOP_PORTAL),
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.DBus.Introspectable",
        "Introspect",
        None,
        Some(glib::VariantTy::new("(s)").unwrap()),
        DBusCallFlags::NONE,
        TIMEOUT.as_millis() as i32,
        gio::Cancellable::NONE,
    );
    let node = reply
        .ok()
        .and_then(|r| r.get::<(String,)>())
        .and_then(|(xml,)| DBusNodeInfo::for_xml(&xml).ok());
    match node {
        Some(node) => report_interfaces(report, &node),
        None => report.problem(
            "Desktop portal: could not read interfaces.",
            "Check systemctl --user status xdg-desktop-portal.service and restart the patched frontend.",
        ),
    }
    check_prompt_helpers(report, &bus);
}

fn report_interfaces(report: &mut Report, node: &DBusNodeInfo) {
    let mut missing = false;
    for portal in PORTALS {
        let name = format!("org.freedesktop.portal.experimental.{portal}");
        if node.lookup_interface(&name).is_some() {
            report.line(&format!("{name}: exposed"));
        } else {
            missing = true;
            report.line(&format!("{name}: not exposed"));
        }
    }
    if missing {
        report.problem(
            "Model interfaces missing or disabled.",
            &format!("Install the patched xdg-desktop-portal frontend. Include {} in XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL on the frontend service, preserving other entries. Run systemctl --user daemon-reload and systemctl --user restart xdg-desktop-portal.service.", PORTALS.join(",")),
        );
    }
}

fn check_prompt_helpers(report: &mut Report, bus: &gio::DBusConnection) {
    let helpers = bus
        .call_sync(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "GetConnectionUnixProcessID",
            Some(&(DESKTOP_PORTAL,).to_variant()),
            Some(glib::VariantTy::new("(u)").unwrap()),
            DBusCallFlags::NONE,
            TIMEOUT.as_millis() as i32,
            gio::Cancellable::NONE,
        )
        .ok()
        .and_then(|reply| reply.get::<(u32,)>())
        .and_then(|(pid,)| portal_prompt_helpers(&PathBuf::from(format!("/proc/{pid}"))));
    match helpers {
        Some(names) if names.is_empty() => report.problem(
            "Permission prompt helper: neither zenity nor kdialog found on the portal's PATH.",
            "Install zenity or kdialog on the portal frontend's PATH and restart the frontend.",
        ),
        Some(names) => report.line(&format!("Permission prompt helper on the portal's PATH: {}.", names.join(", "))),
        None => report.line("Permission prompt helper: portal PATH could not be inspected. Verify that the frontend can run zenity or kdialog."),
    }
}

fn portal_prompt_helpers(proc_dir: &Path) -> Option<Vec<&'static str>> {
    let environment = std::fs::read(proc_dir.join("environ")).ok()?;
    std::fs::metadata(proc_dir.join("root")).ok()?;
    let path = environment
        .split(|&b| b == 0)
        .find_map(|s| s.strip_prefix(b"PATH="))?;
    let dirs: Vec<_> = std::env::split_paths(OsStr::from_bytes(path))
        .map(|dir| match dir.strip_prefix("/") {
            Ok(relative) => proc_dir.join("root").join(relative),
            Err(_) => proc_dir.join("cwd").join(dir),
        })
        .collect();
    Some(
        ["zenity", "kdialog"]
            .into_iter()
            .filter(|name| {
                dirs.iter()
                    .any(|dir| glib::find_program_in_path(dir.join(name)).is_some())
            })
            .collect(),
    )
}

fn check_local_oci_tools(report: &mut Report) {
    for (name, purpose) in [
        ("crun", "launch OCI runtimes"),
        ("skopeo", "fetch OCI images"),
    ] {
        if glib::find_program_in_path(name).is_some() {
            report.line(&format!("{name}: found on local PATH."));
        } else {
            report.line(&format!("{name}: missing from local PATH. Verify that the daemon can run {name} to {purpose}."));
        }
    }
}

fn check_daemon(report: &mut Report) {
    use inference::VarlinkClientInterface;
    use models::VarlinkClientInterface as _;

    let Ok(conn) = aileron_ipc::client::connect_with_timeout(TIMEOUT) else {
        report.problem(
            "Daemon: unreachable. Profile assignments and runtime availability not checked.",
            "Start aileron-daemon or run systemctl --user start aileron-daemon.service. Check that the client and daemon use the same runtime directory.",
        );
        return;
    };
    let mut models = models::VarlinkClient::new(conn.clone());
    let Ok(manifests) = models.list_runtime_manifests().call() else {
        report.problem(
            "Daemon: socket connected but runtime manifest query failed. Task availability not checked.",
            "Check systemctl --user status aileron-daemon.service and that the client and daemon versions match.",
        );
        return;
    };
    report.line("Daemon: reachable.");
    if manifests.runtimes.is_empty() {
        report.line("Runtime manifests: none. Install the distro runtime manifests to use catalog profiles.");
    } else {
        report.line(&format!("Runtime manifests: {}.", manifests.runtimes.len()));
    }

    match models.count_installed_runtime_images().call() {
        Ok(reply) => report.line(&format!("Installed runtime images: {}.", reply.count)),
        Err(_) => report.problem(
            "Installed runtime image count unavailable.",
            "Check that the daemon is up to date and can read its user and system runtime stores.",
        ),
    }

    let mut client = inference::VarlinkClient::new(conn);
    let mut tasks = BTreeMap::<_, Vec<_>>::new();
    for &task in SUPPORTED_USE_CASES {
        let reply = client
            .get_use_case_availability(MANAGER_APP_ID.into(), task.into())
            .call();
        let Ok(reply) = reply else {
            report.problem(
                "Daemon: task availability query failed; task results are incomplete.",
                "Check the daemon service and that the client and daemon versions match.",
            );
            break;
        };
        let availability = reply.availability;
        let code = availability.code.unwrap_or_else(|| {
            if availability.is_available {
                "available"
            } else {
                "legacy_unavailable"
            }
            .into()
        });
        tasks.entry(code).or_default().push(task);
    }
    for (code, group) in tasks {
        let (label, fix) = task_result(&code);
        let message = format!("{label}: {}.", group.join(", "));
        if let Some(fix) = fix {
            report.problem(&message, fix);
        } else {
            report.line(&message);
        }
    }
}

fn task_result(code: &str) -> (&'static str, Option<&'static str>) {
    match code {
        "available" => ("Assigned with a local runtime", None),
        "legacy_unavailable" => (
            "Task unavailable",
            Some("Update the daemon for detailed availability diagnostics."),
        ),
        "unsupported_use_case" => (
            "Task unsupported by this daemon",
            Some("Update the daemon to a version that supports this task."),
        ),
        "no_profile_assigned" => (
            "Unassigned (choose a profile in Task Assignments to use these tasks)",
            None,
        ),
        "profile_not_installed" => (
            "Assigned profile not installed",
            Some("Select an installed profile in Task Assignments."),
        ),
        "runtime_missing" => (
            "Runtime image missing",
            Some(
                "Install the matching distro runtime package or reinstall the profile. Use Profile Library for catalog profiles, or Installed Profiles → Add from URL for custom profiles.",
            ),
        ),
        "runtime_unsupported" => (
            "No compatible runtime variant",
            Some(
                "Install a runtime manifest for this host or assign a profile with a supported runtime.",
            ),
        ),
        "artifact_missing" => (
            "Model artifacts missing or incompatible",
            Some("Restore the profile's model files or assign another compatible profile."),
        ),
        "permission_denied" => (
            "Availability hidden by manager permission",
            Some("Review the manager's capability decision in App Permissions."),
        ),
        _ => (
            "Task availability unknown",
            Some("Check that the client and daemon versions match."),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_helpers_follow_the_frontends_path() {
        use std::os::unix::fs::PermissionsExt;

        let proc = tempfile::tempdir().unwrap();
        let bin = proc.path().join("root/helpers");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("zenity"), b"").unwrap();
        std::fs::set_permissions(bin.join("zenity"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let env = proc.path().join("environ");
        assert_eq!(portal_prompt_helpers(proc.path()), None);
        std::fs::write(&env, b"PATH=/other\0").unwrap();
        assert_eq!(portal_prompt_helpers(proc.path()), Some(vec![]));
        std::fs::write(&env, b"OTHER=private\0PATH=/helpers\0").unwrap();
        assert_eq!(portal_prompt_helpers(proc.path()), Some(vec!["zenity"]));
    }

    #[test]
    fn reports_only_interfaces_exposed_on_the_desktop_object() {
        let node = DBusNodeInfo::for_xml(
            "<node>
               <interface name='org.freedesktop.portal.experimental.Language1'/>
               <interface name='org.freedesktop.portal.experimental.Vision10'/>
               <node name='child'><interface name='org.freedesktop.portal.experimental.SpokenLanguage1'/></node>
             </node>",
        )
        .unwrap();
        let mut report = Report::new();
        report_interfaces(&mut report, &node);
        assert!(report.needs_attention);
        assert!(report.text.contains("Language1: exposed"));
        assert!(report.text.contains("SpokenLanguage1: not exposed"));
        assert!(report.text.contains("Vision1: not exposed"));
    }
}
