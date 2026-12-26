use std::{
    io::Write,
    process::{Command, Output, Stdio},
};

#[test]
fn excluding_a_key_header_does_not_expose_the_key() {
    let output = analyze(&["--preview", "--exclude", "1"], b"-----BEGIN OPENSSH PRIVATE KEY-----\nprivate\n-----END OPENSSH PRIVATE KEY-----\ndisk-failed\n");
    let preview = String::from_utf8(output.stdout).unwrap();
    assert!(
        preview.contains("disk-failed") && !preview.contains("private"),
        "{preview}"
    );
}

#[test]
fn unreachable_portal_does_not_fall_back_to_local_checks() {
    let output = analyze(&[], &vec![b'a'; 65536]);
    assert_eq!(output.status.code(), Some(3));
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("portal"));
}

#[test]
fn preview_excludes_lines_and_masks_secrets_without_contacting_the_portal() {
    let output = analyze(&["--preview", "--exclude", "2", "Why?"], b"failure\x1b[31m password='hidden value'\nprivate\nAuthorization: Bearer abc123\nhttps://me:secret@example.net\n");
    assert!(output.status.success());
    let preview = String::from_utf8(output.stdout).unwrap();
    assert!(
        preview.contains("failure") && preview.contains("Why?") && preview.contains("[redacted]")
    );
    for secret in ["hidden", "value", "private", "abc123", "secret", "\x1b"] {
        assert!(!preview.contains(secret), "{preview}");
    }
}

fn analyze(args: &[&str], log: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_aileron-assist"))
        .arg("analyze")
        .args(args)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent/assist")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(log).ok();
    child.wait_with_output().unwrap()
}

#[test]
fn rejects_invalid_logs_before_connecting() {
    for (input, reason) in [
        (&b" \n"[..], "empty"),
        (&b"\xff"[..], "UTF-8"),
        (&b"ab\0cd"[..], "NUL"),
        (&vec![b'a'; 65537], "65536"),
    ] {
        let output = analyze(&[], input);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&output.stderr).contains(reason),
            "{output:?}"
        );
    }
}
