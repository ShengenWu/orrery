use std::path::{Path, PathBuf};

pub fn qb_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("QB_BIN").filter(|value| !value.is_empty()) {
        return path.into();
    }
    locate_qb_from(&std::env::current_exe().unwrap())
        .expect("build qb-cli or set QB_BIN")
}

pub fn locate_qb_from(exe: &Path) -> Option<PathBuf> {
    // Cargo places test binaries under the profile's deps/ or build/ directory.
    // The profile can have any name and the target directory can be customized.
    for dir in exe.ancestors().skip(1) {
        if matches!(dir.file_name().and_then(|s| s.to_str()), Some("deps" | "build")) {
            let profile = dir.parent()?;
            let candidate = profile.join(format!("qb{}", std::env::consts::EXE_SUFFIX));
            return candidate.is_file().then_some(candidate);
        }
    }
    None
}
