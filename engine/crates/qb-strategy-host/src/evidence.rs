use anyhow::{Context, Result, bail, ensure};
use qb_schema::{Sha256, sha256_hex};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

/// Hash files in UTF-8 relative path order, using `/` separators.
/// Each entry encodes the path length, path bytes, content length, then content bytes.
/// Both lengths are unsigned 64-bit big-endian byte counts.
pub fn hash_directory(root: &Path) -> Result<String> {
    let resolved = fs::canonicalize(root).with_context(|| format!("resolve {}", root.display()))?;
    if root.symlink_metadata()?.is_symlink() {
        let parent = root
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        ensure!(
            resolved.starts_with(fs::canonicalize(parent)?),
            "symlink escapes its directory: {}",
            root.display()
        );
    }

    let mut files = BTreeMap::new();
    let metadata = resolved.metadata()?;
    if metadata.is_dir() {
        collect_files(&resolved, &resolved, "", &mut Vec::new(), &mut files)?;
    } else if metadata.is_file() {
        files.insert(file_name(root)?.to_owned(), resolved);
    } else {
        bail!("expected a file or directory: {}", root.display());
    }

    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    for (relative, path) in files {
        let file = File::open(&path).with_context(|| format!("open {}", path.display()))?;
        let length = file.metadata()?.len();
        hash.update(&(relative.len() as u64).to_be_bytes());
        hash.update(relative.as_bytes());
        hash.update(&length.to_be_bytes());
        let mut content = file.take(length);
        while content.limit() > 0 {
            let count = content.read(&mut buffer)?;
            ensure!(count > 0, "file shrank while hashing: {}", path.display());
            hash.update(&buffer[..count]);
        }
        ensure!(
            content.into_inner().read(&mut buffer[..1])? == 0,
            "file grew while hashing: {}",
            path.display()
        );
    }
    Ok(hash.finalize_hex())
}

fn file_name(path: &Path) -> Result<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("expected a UTF-8 filename: {}", path.display()))
}

fn collect_files(
    root: &Path,
    directory: &Path,
    prefix: &str,
    ancestors: &mut Vec<PathBuf>,
    files: &mut BTreeMap<String, PathBuf>,
) -> Result<()> {
    ensure!(
        !ancestors.iter().any(|ancestor| ancestor == directory),
        "directory symlink cycle at {}",
        directory.display()
    );
    ancestors.push(directory.to_owned());
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let name = file_name(&path)?;
        if matches!(name, "__pycache__" | ".git") || name.ends_with(".pyc") {
            continue;
        }
        let relative = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let resolved =
            fs::canonicalize(&path).with_context(|| format!("resolve {}", path.display()))?;
        ensure!(
            resolved.starts_with(root),
            "symlink escapes strategy directory: {}",
            path.display()
        );
        let metadata = resolved.metadata()?;
        if metadata.is_dir() {
            collect_files(root, &resolved, &relative, ancestors, files)?;
        } else if metadata.is_file() {
            files.insert(relative, resolved);
        } else {
            bail!("expected a file or directory: {}", path.display());
        }
    }
    ancestors.pop();
    Ok(())
}

pub fn hash_packages(packages: &[String]) -> (Vec<String>, String) {
    let mut sorted = packages.to_vec();
    sorted.sort();
    sorted.dedup();
    let hash = sha256_hex(sorted.join("\n").as_bytes());
    (sorted, hash)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "qb-evidence-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn write(&self, path: &str, bytes: &[u8]) {
            let path = self.0.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        fn hash(&self) -> String {
            hash_directory(&self.0).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn directory_order_is_stable_and_paths_and_contents_affect_hash() {
        let first = TempDir::new();
        first.write("z.py", b"z");
        first.write("nested/a.py", b"a");
        let second = TempDir::new();
        second.write("nested/a.py", b"a");
        second.write("z.py", b"z");
        let hash = first.hash();
        assert_eq!(hash, second.hash());
        fs::rename(second.0.join("z.py"), second.0.join("b.py")).unwrap();
        assert_ne!(hash, second.hash());
        fs::rename(second.0.join("b.py"), second.0.join("z.py")).unwrap();
        second.write("z.py", b"y");
        assert_ne!(hash, second.hash());
    }

    #[test]
    fn content_and_path_boundaries_are_unambiguous() {
        let first = TempDir::new();
        first.write("a", b"bc");
        let second = TempDir::new();
        second.write("ab", b"c");
        assert_ne!(first.hash(), second.hash());
        first.write("d", b"ef");
        second.write("de", b"f");
        assert_ne!(first.hash(), second.hash());
        assert_eq!(hash_directory(&first.0.join("a")).unwrap(), {
            let encoded = [
                1u64.to_be_bytes().as_slice(),
                b"a",
                2u64.to_be_bytes().as_slice(),
                b"bc",
            ]
            .concat();
            sha256_hex(&encoded)
        });
        second.write("other/a", b"bc");
        assert_eq!(
            hash_directory(&first.0.join("a")).unwrap(),
            hash_directory(&second.0.join("other/a")).unwrap()
        );
        assert_ne!(
            hash_directory(&first.0.join("a")).unwrap(),
            hash_directory(&second.0.join("ab")).unwrap()
        );
    }

    #[test]
    fn ignores_python_cache_and_git_metadata() {
        let root = TempDir::new();
        root.write("main.py", b"strategy");
        let hash = root.hash();
        root.write("nested/__pycache__/module.py", b"generated");
        root.write(".git/config", b"private metadata");
        root.write("nested/module.pyc", b"generated");
        assert_eq!(hash, root.hash());
    }

    #[cfg(unix)]
    #[test]
    fn resolves_internal_links_but_rejects_escape_and_cycles() {
        use std::os::unix::fs::symlink;

        let root = TempDir::new();
        root.write("nested/strategy.py", b"code");
        symlink("nested", root.0.join("alias")).unwrap();
        let copy = TempDir::new();
        copy.write("nested/strategy.py", b"code");
        copy.write("alias/strategy.py", b"code");
        assert_eq!(root.hash(), copy.hash());
        symlink(&copy.0, root.0.join("escape")).unwrap();
        assert!(
            hash_directory(&root.0)
                .unwrap_err()
                .to_string()
                .contains("escapes")
        );
        fs::remove_file(root.0.join("escape")).unwrap();
        symlink("..", root.0.join("nested/loop")).unwrap();
        assert!(
            hash_directory(&root.0)
                .unwrap_err()
                .to_string()
                .contains("cycle")
        );
    }

    #[test]
    fn packages_are_sorted_deduplicated_and_hashed_with_newlines() {
        let input = ["z==1".into(), "a==2".into(), "z==1".into()];
        let (packages, hash) = hash_packages(&input);
        assert_eq!(packages, ["a==2", "z==1"]);
        assert_eq!(hash, sha256_hex(b"a==2\nz==1"));
        assert_eq!(hash_packages(&packages), (packages, hash));
    }
}
