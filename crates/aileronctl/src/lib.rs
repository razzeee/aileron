use std::collections::BTreeMap;
use std::fmt::Write;
use std::time::Duration;

use aileron_varlink::{SUPPORTED_USE_CASES, inference, models};
use gio::{DBusCallFlags, DBusNodeInfo, glib};

const TIMEOUT: Duration = Duration::from_secs(3);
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
    check_helpers(&mut report);
    check_daemon(&mut report);
    report
}

fn check_portal(report: &mut Report) {
    let Ok(bus) = gio::bus_get_sync(gio::BusType::Session, gio::Cancellable::NONE) else {
        report.problem(
            "Desktop portal: session bus unreachable; model interfaces not checked.",
            "Run the check inside the same graphical login as the app.",
        );
        return;
    };
    let reply = bus.call_sync(
        Some("org.freedesktop.portal.Desktop"),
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
            "Install the patched xdg-desktop-portal frontend. Include Language1,SpokenLanguage1,Vision1 in XDG_DESKTOP_PORTAL_ENABLE_EXPERIMENTAL on the frontend service, preserving other entries. Run systemctl --user daemon-reload and systemctl --user restart xdg-desktop-portal.service.",
        );
    }
}

fn check_helpers(report: &mut Report) {
    let found = |name: &str| glib::find_program_in_path(name).is_some();
    let helpers: Vec<_> = ["zenity", "kdialog"]
        .into_iter()
        .filter(|name| found(name))
        .collect();
    if helpers.is_empty() {
        report.problem(
            "Permission prompt helper: neither zenity nor kdialog found on local PATH.",
            "Install zenity or kdialog and make it available on the portal frontend's PATH.",
        );
    } else {
        report.line(&format!(
            "Permission prompt helper on local PATH: {}.",
            helpers.join(", ")
        ));
    }
    for (name, purpose) in [
        ("crun", "launch OCI runtimes"),
        ("skopeo", "fetch OCI images"),
    ] {
        if found(name) {
            report.line(&format!("{name}: found on local PATH."));
        } else {
            report.problem(
                &format!("{name}: missing from local PATH."),
                &format!("Install {name} and make it available on the daemon's PATH to {purpose}."),
            );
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

    let mut client = inference::VarlinkClient::new(conn);
    let mut tasks = BTreeMap::<_, Vec<_>>::new();
    for &task in SUPPORTED_USE_CASES {
        let reply = client
            .get_use_case_availability("org.aileron.Manager".into(), task.into())
            .call();
        let Ok(reply) = reply else {
            report.problem(
                "Daemon: task availability query failed; task results are incomplete.",
                "Check the daemon service and that the client and daemon versions match.",
            );
            break;
        };
        tasks
            .entry(task_result(&reply.availability.code))
            .or_default()
            .push(task);
    }
    for ((label, fix), group) in tasks {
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
        "no_profile_assigned" => (
            "Unassigned (choose a profile in Profiles → Tasks to use these tasks)",
            None,
        ),
        "profile_not_installed" => (
            "Assigned profile not installed",
            Some("Select an installed profile in Profiles → Tasks."),
        ),
        "runtime_missing" => (
            "Runtime image missing",
            Some(
                "Install the matching distro runtime package or reinstall the profile from Profiles.",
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
            Some("Review the manager's capability decision in Permissions."),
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
