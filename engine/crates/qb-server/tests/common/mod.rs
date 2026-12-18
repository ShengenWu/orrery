use std::path::{Path, PathBuf};

pub fn qb_binary() -> PathBuf {
    if let Some(path) = std::env::var_os("QB_BIN").filter(|value| !value.is_empty()) {
        return path.into();
    }
    locate_qb_from(&std::env::current_exe().unwrap())
        .expect("build qb-cli or set QB_BIN")
}

pub fn locate_qb_from(exe: &Path) -> Option<PathBuf> {
    let candidate = |profile: &Path| {
        let qb = profile.join(format!("qb{}", std::env::consts::EXE_SUFFIX));
        qb.is_file().then_some(qb)
    };
    for dir in exe.ancestors().skip(1) {
        if dir.join(".cargo-lock").is_file() {
            return candidate(dir);
        }
        let tag = dir.join("CACHEDIR.TAG");
        if std::fs::read_to_string(tag).ok().and_then(|s| s.lines().next().map(str::to_owned)).as_deref()
            == Some("Signature: 8a477f597d28d172789f06886806bc55")
        {
            let relative = exe.strip_prefix(dir).ok()?;
            let parts: Vec<_> = relative.components().collect();
            let name = |index: usize| parts.get(index)?.as_os_str().to_str();
            let first = name(0)?;
            let second = name(1)?;
            let reserved = |s: &str| matches!(s, "build" | "deps" | "out");
            if reserved(first) { return None; }
            let profile = if parts.len() == 2 || matches!(second, "build" | "deps") {
                dir.join(first)
            } else if first.split('-').count() >= 3 && !reserved(second)
                && (parts.len() == 3 || matches!(name(2), Some("build" | "deps")))
            {
                dir.join(first).join(second)
            } else {
                return None;
            };
            return candidate(&profile);
        }
    }
    None
}
