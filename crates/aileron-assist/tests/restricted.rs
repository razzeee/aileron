use std::process::Command;

#[test]
fn helper_rejects_commands_paths_offsets_and_scope_changes() {
    let id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    for args in [
        vec!["/bin/sh", "-c", "id"],
        vec!["0", "failures"],
        vec![id, "--file=/tmp/log"],
        vec![id, "unit", "/tmp/gdm.service"],
        vec![id, "unit", "*.service"],
        vec![id, "unit", "gdm.service", "+", "_PID=1"],
        vec![id, "errors", "--boot=0"],
        vec![id, "unit", "a.service\nb.service"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_aileron-assist-journal"))
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        assert!(output.stdout.is_empty());
    }
}
