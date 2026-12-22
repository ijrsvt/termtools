//! Find and exec the command an overlay tool shadows (Rust twin of termtools/go/overlay).
use std::env;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;

/// The overlay directory: `$OVERLAY_BIN` or `~/.local/overlay/bin`.
pub fn bin() -> PathBuf {
    env::var_os("OVERLAY_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(".local/overlay/bin")
        })
}

/// Every executable called `name` on PATH, in order.
pub fn all(name: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        let p = dir.join(name);
        let ok = p
            .metadata()
            .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false);
        if ok && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

pub fn shadowed(p: &std::path::Path) -> bool {
    p.starts_with(bin())
}

/// First `name` on PATH outside the overlay.
pub fn real(name: &str) -> Option<PathBuf> {
    all(name).into_iter().find(|p| !shadowed(p))
}

/// Replace this process with the real `name`. Only returns on error.
pub fn exec_real(name: &str, args: impl IntoIterator<Item = String>) -> std::io::Error {
    match real(name) {
        Some(p) => Command::new(p).arg0(name).args(args).exec(),
        None => std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("{name}: no non-overlay binary on PATH"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn real_skips_overlay() {
        let tmp = env::temp_dir().join(format!("overlay-test-{}", std::process::id()));
        let (ov, sys) = (tmp.join("overlay"), tmp.join("sys"));
        for d in [&ov, &sys] {
            fs::create_dir_all(d).unwrap();
            let f = d.join("tool");
            fs::write(&f, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&f, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // SAFETY: single-threaded test that owns these vars.
        unsafe {
            env::set_var("OVERLAY_BIN", &ov);
            env::set_var("PATH", env::join_paths([&ov, &sys]).unwrap());
        }
        assert_eq!(all("tool").len(), 2);
        assert_eq!(real("tool"), Some(sys.join("tool")));
        fs::remove_dir_all(tmp).ok();
    }
}
