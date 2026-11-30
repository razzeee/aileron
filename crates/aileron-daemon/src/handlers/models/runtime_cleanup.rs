//! Remove retired or staging OCI trees, whose image-supplied directories may
//! not be writable by their owner. Callers must exclusively own the tree.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub(super) fn remove_runtime_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            make_directories_removable(path)?;
            fs::remove_dir_all(path)
        }
        Err(error) => Err(error),
    }
}

fn make_directories_removable(path: &Path) -> io::Result<()> {
    // Never follow image symlinks or chmod regular files: a file can be a hard
    // link to another image, and neither target's permissions should change.
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Ok(());
    }
    let mut permissions = metadata.permissions();
    if permissions.mode() & 0o700 != 0o700 {
        permissions.set_mode(permissions.mode() | 0o700);
        fs::set_permissions(path, permissions)?;
    }
    for entry in fs::read_dir(path)? {
        make_directories_removable(&entry?.path())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn removes_restrictive_directories_without_changing_link_targets() {
        let fixture = tempfile::tempdir().unwrap();
        let outside = fixture.path().join("outside");
        let root = fixture.path().join("retired");
        let bin = root.join("usr/bin");
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&bin).unwrap();
        fs::write(outside.join("keep"), "keep").unwrap();
        fs::set_permissions(outside.join("keep"), fs::Permissions::from_mode(0o444)).unwrap();
        fs::hard_link(outside.join("keep"), bin.join("tool")).unwrap();
        symlink(&outside, root.join("absolute-link")).unwrap();
        symlink("../outside", root.join("relative-link")).unwrap();
        symlink("/missing-aileron-test-target", root.join("dangling-link")).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o000)).unwrap();
        fs::set_permissions(root.join("usr"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();

        let result = remove_runtime_tree(&root);
        let outside_mode = fs::metadata(&outside).unwrap().permissions().mode() & 0o777;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert!(!root.exists());
        assert_eq!(outside_mode, 0o555);
        assert_eq!(fs::read_to_string(outside.join("keep")).unwrap(), "keep");
        assert_eq!(
            fs::metadata(outside.join("keep"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o444
        );
        remove_runtime_tree(&root).expect("already removed is harmless");
    }

    #[test]
    fn removes_root_symlink_without_traversing_it() {
        let fixture = tempfile::tempdir().unwrap();
        let target = fixture.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), "keep").unwrap();
        let link = fixture.path().join("rootfs");
        symlink(&target, &link).unwrap();
        remove_runtime_tree(&link).unwrap();
        assert!(fs::symlink_metadata(link).is_err());
        assert_eq!(fs::read_to_string(target.join("keep")).unwrap(), "keep");
    }
}
