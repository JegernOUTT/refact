pub mod bindings;
pub mod client;
pub mod convert;
pub mod kernel;
pub mod protocol;
mod shims;
pub mod snapshot;
pub mod worker;

pub mod hostfs;
pub mod write_revocation;

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::client::running_image_program;
    use std::{env, fs, os::unix::fs::DirBuilderExt, path::PathBuf, process::Command};

    const CHILD_ENV: &str = "REFACT_TEST_UNLINK_RUNNING_IMAGE";
    const CHILD_TEST: &str = "tests::running_image_after_unlink_child";

    #[test]
    fn running_image_after_unlink() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        let exe = env::current_exe().unwrap();
        let dir = exe
            .parent()
            .unwrap()
            .join(format!("worker-reexec-{:016x}", rand::random::<u64>()));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let dir = Cleanup(dir);
        let link = dir.0.join("kernel-test");
        if fs::hard_link(&exe, &link).is_err() {
            fs::copy(&exe, &link).unwrap();
        }
        let output = Command::new(&link)
            .args(["--exact", CHILD_TEST])
            .env(CHILD_ENV, &link)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            !link.exists(),
            "the test child did not unlink its executable"
        );
    }

    #[test]
    fn running_image_after_unlink_child() {
        let Some(link) = env::var_os(CHILD_ENV).map(PathBuf::from) else {
            return;
        };
        assert_eq!(env::current_exe().unwrap(), link);
        fs::remove_file(&link).unwrap();
        let deleted = env::current_exe().unwrap();
        let error = Command::new(&deleted).arg("--list").status().unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
        let reexec = Command::new(running_image_program().unwrap())
            .args(["--exact", CHILD_TEST])
            .env_remove(CHILD_ENV)
            .status()
            .unwrap();
        assert!(reexec.success());
    }
}
