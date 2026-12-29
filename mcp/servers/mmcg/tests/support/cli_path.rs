use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

const SYSTEM_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";

pub(super) fn isolated(temp: &Path, client_bin: Option<&Path>) -> OsString {
    let mut dirs: Vec<_> = client_bin.into_iter().map(Path::to_owned).collect();
    if cfg!(target_os = "macos") {
        // Avoid the /usr/bin/git launcher on each snapshot without adding all of Xcode to PATH.
        let bin = temp.join("git-bin");
        std::fs::create_dir(&bin).unwrap();
        std::os::unix::fs::symlink(apple_git(), bin.join("git")).unwrap();
        dirs.push(bin);
    }
    dirs.extend(env::split_paths(SYSTEM_PATH));
    env::join_paths(dirs).unwrap()
}

fn apple_git() -> &'static Path {
    static GIT: OnceLock<PathBuf> = OnceLock::new();
    GIT.get_or_init(|| {
        let output = Command::new("/usr/bin/xcrun")
            .env_clear()
            .env("PATH", SYSTEM_PATH)
            .args(["--find", "git"])
            .output()
            .expect("run xcrun to locate Git");
        assert!(
            output.status.success(),
            "xcrun --find git failed: {output:?}"
        );
        let git = PathBuf::from(std::str::from_utf8(&output.stdout).unwrap().trim_end());
        assert!(
            git.is_absolute() && git.is_file(),
            "invalid Git path: {git:?}"
        );
        git
    })
}
