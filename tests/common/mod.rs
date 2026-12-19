//! Resolve a physical fixture by its readable stem, without predicting random IDs.
pub fn note(root: &std::path::Path, path: &str) -> std::path::PathBuf {
    let key = root.join(path);
    let prefix = format!("{}.", key.file_stem().unwrap().to_str().unwrap());
    let matches: Vec<_> = std::fs::read_dir(key.parent().unwrap())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let file = entry.file_name();
            file.to_str()
                .and_then(|s| s.strip_prefix(&prefix))
                .and_then(|s| s.strip_suffix(".md"))
                .is_some_and(|s| {
                    s.len() == 16
                        && s.bytes()
                            .all(|b| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&b))
                })
        })
        .collect();
    assert!(matches.len() <= 1, "duplicate {path}");
    matches.first().map(|e| e.path()).unwrap_or(key)
}

pub fn stem(root: &std::path::Path, relative: &str) -> String {
    let p = note(root, &format!("Agents/@jarvis.tony/{relative}.md"));
    assert!(p.is_file(), "{}", p.display());
    p.file_stem().unwrap().to_str().unwrap().to_owned()
}
