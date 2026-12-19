use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(PartialEq, Eq)]
pub(super) struct Snapshot {
    files: BTreeMap<PathBuf, String>,
}

impl Snapshot {
    pub(super) fn capture<'a>(roots: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut files = BTreeMap::new();
        for root in roots {
            let src = root.join("src");
            if src.is_dir() {
                collect_rs(&src, &mut files);
            }
        }
        Self { files }
    }
}

fn collect_rs(dir: &Path, out: &mut BTreeMap<PathBuf, String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs")
            && let Ok(text) = std::fs::read_to_string(&path)
        {
            let key = path.canonicalize().unwrap_or(path);
            out.insert(key, text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_track_edits_additions_and_removals() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        let capture = || Snapshot::capture([dir.path()]);
        let file = src.join("lib.rs");
        std::fs::write(&file, "fn first() {}").unwrap();
        let first = capture();
        std::fs::write(&file, "fn second() {}").unwrap();
        let second = capture();
        std::fs::write(&file, "fn first() {}").unwrap();
        assert!(first != second);
        assert!(first == capture());

        let other = src.join("other.rs");
        std::fs::write(&other, "fn added() {}").unwrap();
        let added = capture();
        assert!(first != added);
        std::fs::write(&other, "fn changed() {}").unwrap();
        assert!(added != capture());
        std::fs::remove_file(&other).unwrap();
        assert!(first == capture());
    }
}
