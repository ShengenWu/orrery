use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=QB_GIT_SHA");
    println!("cargo:rerun-if-changed=build.rs");

    let version = env!("CARGO_PKG_VERSION");
    let sha = match env::var("QB_GIT_SHA") {
        Ok(sha) if !sha.is_empty() => {
            assert!(
                valid_short_sha(&sha),
                "QB_GIT_SHA must be an abbreviated hexadecimal Git commit ID (8 to 40 digits)"
            );
            Some(sha)
        }
        Ok(_) | Err(env::VarError::NotPresent) => checkout_sha(),
        Err(env::VarError::NotUnicode(_)) => panic!("QB_GIT_SHA must be ASCII hexadecimal"),
    };
    let cli_version = match sha {
        Some(sha) => format!("{version} ({sha})"),
        None => version.to_owned(),
    };
    println!("cargo:rustc-env=QB_CLI_VERSION={cli_version}");
}

fn valid_short_sha(sha: &str) -> bool {
    (8..=40).contains(&sha.len()) && sha.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn checkout_sha() -> Option<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    // An archive can be unpacked beneath an unrelated Git checkout.
    if !root.join(".git").exists() {
        return None;
    }

    let direct_head = root.join(".git/HEAD");
    if direct_head.is_file() {
        println!("cargo:rerun-if-changed={}", direct_head.display());
    } else if root.join(".git").is_file() {
        watch_git_path(&root, "HEAD");
    }
    if let Some(head_ref) = git(&root, &["symbolic-ref", "-q", "HEAD"]) {
        // HEAD itself is unchanged when a new commit advances its branch.
        watch_git_path(&root, &head_ref);
        watch_git_path(&root, "packed-refs");
    }
    git(&root, &["rev-parse", "--short=8", "HEAD"]).filter(|sha| valid_short_sha(sha))
}

fn watch_git_path(root: &Path, name: &str) {
    if let Some(path) = git(root, &["rev-parse", "--git-path", name]) {
        let path = root.join(PathBuf::from(path));
        if path.is_file() {
            println!("cargo:rerun-if-changed={}", path.display());
        }
    }
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    Some(value.trim_end().to_owned())
}
