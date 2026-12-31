use super::*;
use serde_json::Value;

/// Called under profiles.lock. Preflight the entire conversion, then back up
/// only files which will change. The index is the last commit, so retries
/// after an interruption can finish without reintroducing inactive logins.
pub(super) fn migrate(
    paths: &Paths,
    index: &mut ProfilesIndex,
    original: &str,
) -> Result<bool, String> {
    if index.version > PROFILES_INDEX_VERSION {
        return Err("Newer profile store detected. Update codex-profiles before writing.".into());
    }
    if index.version == PROFILES_INDEX_VERSION && !has_legacy_schema(original) {
        cleanup_legacy(paths);
        return Ok(false);
    }
    let active = active_bytes(paths);
    let mut expected = Files::new();
    let mut saved = Files::from([(paths.profiles_index.clone(), original.as_bytes().to_vec())]);
    for path in profile_files(&paths.profiles)? {
        let Some(id) = profile_id_from_path(&path) else {
            continue;
        };
        let raw = fs::read(&path).map_err(|e| e.to_string())?;
        let Ok(mut value) = serde_json::from_slice::<Value>(&raw) else {
            expected.insert(path, raw);
            continue;
        };
        let isolated = sessions::isolate(&mut value)?;
        let parsed = crate::auth::document_tokens(&path, &value);
        if let Ok(tokens) = &parsed {
            update_profiles_index_entry(index, &id, Some(tokens), None);
        }
        if isolated {
            if path.is_symlink() || parsed.is_err() {
                return Err(
                    "Cannot safely migrate this linked profile. Check saved logins.".into(),
                );
            }
            expected.insert(path.clone(), serde_json::to_vec_pretty(&value).unwrap());
            saved.insert(path, raw);
        } else {
            expected.insert(path, raw);
        }
    }
    let dir = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    let backup = paths.profiles.join(format!(
        "migration-v4-{}",
        jiff::Timestamp::now().as_nanosecond()
    ));
    dir.create(&backup)
        .map_err(|e| format!("Cannot create migration backup: {e}"))?;
    let result = (|| {
        for (source, bytes) in &saved {
            let dest = backup.join(source.file_name().unwrap());
            crate::common::write_atomic_private(&dest, bytes)?;
        }
        for (path, raw) in &saved {
            if path == &paths.profiles_index {
                continue;
            }
            if fs::read(path).map_err(|e| e.to_string())? != *raw {
                return Err(AUTH_ERR_REFRESH_STATE_CHANGED.into());
            }
            crate::common::write_atomic_private(path, &expected[path])?;
        }
        if index_contents(paths)?.as_deref() != Some(original) {
            return Err(AUTH_ERR_REFRESH_STATE_CHANGED.into());
        }
        index.version = PROFILES_INDEX_VERSION;
        write_profiles_index(paths, index)?;
        let cleanup = active.and_then(|before| {
            verify_and_remove(paths, &backup, before.as_deref(), Some((&expected, &saved)))
        });
        if let Err(reason) = cleanup {
            retained(&backup, &reason);
        }
        Ok(true)
    })();
    if result.is_err() {
        retained(&backup, "Migration did not finish");
    }
    result
}

type Files = BTreeMap<PathBuf, Vec<u8>>;
const UNCERTAIN: &str = "Could not verify the migration";
const LEGACY_PREFIX: &str = "backup-before-v4-";

fn retained(dir: &Path, reason: &str) {
    eprintln!(
        "{reason}. Check the private backup in {}. Close Codex and compare the files before restoring any missing profiles. Keep newer logins.",
        dir.display()
    );
}

fn plain(path: &Path, directory: bool) -> Result<fs::Metadata, String> {
    let meta = fs::symlink_metadata(path).map_err(|_| UNCERTAIN)?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(UNCERTAIN.into());
        }
    }
    if (directory && !meta.is_dir()) || (!directory && !meta.is_file()) {
        return Err(UNCERTAIN.into());
    }
    Ok(meta)
}

fn read_regular(path: &Path) -> Result<Vec<u8>, String> {
    plain(path, false)?;
    fs::read(path).map_err(|_| UNCERTAIN.into())
}

fn active_bytes(paths: &Paths) -> Result<Option<Vec<u8>>, String> {
    ensure_file_auth_store(&paths.auth)?;
    if !paths.auth.try_exists().map_err(|_| UNCERTAIN)? && !paths.auth.is_symlink() {
        return Ok(None);
    }
    read_regular(&paths.auth).map(Some)
}

// 0.4.1 had no ownership marker. Only consider directories created at
// the instant encoded in the name, with files written in that same run.
fn cleanup_legacy(paths: &Paths) {
    let Ok(entries) = fs::read_dir(&paths.profiles) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(stamp) = name.to_str().and_then(|s| s.strip_prefix(LEGACY_PREFIX)) else {
            continue;
        };
        if stamp.len() != 19 || !stamp.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(nanos) = stamp.parse::<u64>() else {
            continue;
        };
        let dir = entry.path();
        let Ok(meta) = plain(&dir, true) else {
            continue;
        };
        let when = std::time::UNIX_EPOCH + std::time::Duration::from_nanos(nanos);
        if !created_near(&meta, when, 2) {
            continue;
        }
        if let Err(reason) = active_bytes(paths)
            .and_then(|before| verify_and_remove(paths, &dir, before.as_deref(), None))
        {
            retained(&dir, &reason);
        }
    }
}

fn created_near(meta: &fs::Metadata, when: std::time::SystemTime, seconds: u64) -> bool {
    meta.created().is_ok_and(|t| {
        t.duration_since(when).unwrap_or_else(|e| e.duration())
            <= std::time::Duration::from_secs(seconds)
    })
}

fn verify_and_remove(
    paths: &Paths,
    dir: &Path,
    before: Option<&[u8]>,
    fresh: Option<(&Files, &Files)>,
) -> Result<(), String> {
    plain(&paths.profiles, true)?;
    let folder = plain(dir, true)?;
    let _guard = crate::auth::lock_auth(&paths.auth)?;
    let mut receipts = Vec::new();
    let mut original = None;
    let mut linked = Vec::new();
    let remaining = fs::read_dir(dir).map_err(|_| UNCERTAIN)?;
    for item in remaining {
        let path = item.map_err(|_| UNCERTAIN)?.path();
        let meta = plain(&path, false)?;
        if fresh.is_none() && !created_near(&meta, folder.created().map_err(|_| UNCERTAIN)?, 60) {
            return Err(UNCERTAIN.into());
        }
        let held = crate::common::CreatedFile::observe(&path).map_err(|_| UNCERTAIN)?;
        let raw = read_regular(&path)?;
        let name = path.file_name().ok_or(UNCERTAIN)?;
        let live = paths.profiles.join(name);
        if fresh.is_some_and(|(_, saved)| saved.get(&live) != Some(&raw)) {
            return Err(UNCERTAIN.into());
        }
        if name == "profiles.json" {
            let text = std::str::from_utf8(&raw).map_err(|_| UNCERTAIN)?;
            let index = decode_index(paths, text)?;
            if index.version > PROFILES_INDEX_VERSION
                || (index.version == PROFILES_INDEX_VERSION && !has_legacy_schema(text))
            {
                return Err(UNCERTAIN.into());
            }
            // Old folders have no receipt. Require a complete, unmodified
            // index in the exact format written by the previous client.
            if fresh.is_none()
                && (index.version != 3 || index.profiles.is_empty() || text != index_json(&index))
            {
                return Err(UNCERTAIN.into());
            }
            original = Some(index);
        } else {
            if !is_profile_file(&path) {
                return Err(UNCERTAIN.into());
            }
            let mut value: Value = serde_json::from_slice(&raw).map_err(|_| UNCERTAIN)?;
            let others = value
                .as_object_mut()
                .and_then(|o| o.remove("other_sessions"))
                .ok_or(UNCERTAIN)?;
            linked.extend(others.as_array().ok_or(UNCERTAIN)?.iter().cloned());
            if read_regular(&live)? != serde_json::to_vec_pretty(&value).unwrap() {
                return Err(UNCERTAIN.into());
            }
        }
        receipts.push((path, held, raw));
    }
    let mut rebuilt = original.ok_or(UNCERTAIN)?;
    let labels = labels_from_index(&rebuilt);
    if labels.len()
        != rebuilt
            .profiles
            .values()
            .filter(|entry| entry.label.is_some())
            .count()
    {
        return Err(UNCERTAIN.into());
    }
    let files = profile_files(&paths.profiles)?;
    if fresh.is_none() && rebuilt.profiles.len() != files.len() {
        return Err(UNCERTAIN.into());
    }
    if fresh.is_some_and(|(expected, saved)| {
        expected.len() != files.len() || saved.len() != receipts.len()
    }) {
        return Err(UNCERTAIN.into());
    }
    for file in &files {
        let raw = read_regular(file)?;
        if fresh.is_some_and(|(expected, _)| expected.get(file) != Some(&raw)) {
            return Err(UNCERTAIN.into());
        }
        let value: Value = serde_json::from_slice(&raw).map_err(|_| UNCERTAIN)?;
        let tokens = crate::auth::document_tokens(file, &value).map_err(|_| UNCERTAIN)?;
        if !is_profile_ready(&tokens) || value.get("other_sessions").is_some() {
            return Err(UNCERTAIN.into());
        }
        let id = profile_id_from_path(file).ok_or(UNCERTAIN)?;
        if fresh.is_none()
            && rebuilt
                .profiles
                .get(&id)
                .is_none_or(|entry| entry.account_id.as_deref() != token_account_id(&tokens))
        {
            return Err(UNCERTAIN.into());
        }
        update_profiles_index_entry(&mut rebuilt, &id, Some(&tokens), None);
        linked.retain(|login| login != &value);
    }
    rebuilt.version = PROFILES_INDEX_VERSION;
    if rebuilt.profiles.len() != files.len()
        || read_regular(&paths.profiles_index)? != index_json(&rebuilt).as_bytes()
    {
        return Err(UNCERTAIN.into());
    }
    if let Some(bytes) = before {
        let active: Value = serde_json::from_slice(bytes).map_err(|_| UNCERTAIN)?;
        linked.retain(|login| {
            !active["other_sessions"]
                .as_array()
                .is_some_and(|a| a.contains(login))
        });
        let mut root = active;
        sessions::isolate(&mut root)?;
        if !is_profile_ready(
            &crate::auth::document_tokens(&paths.auth, &root).map_err(|_| UNCERTAIN)?,
        ) {
            return Err(UNCERTAIN.into());
        }
        linked.retain(|login| login != &root);
    }
    if !linked.is_empty() {
        return Err("A linked login may exist only in the backup".into());
    }
    if active_bytes(paths)?.as_deref() != before {
        return Err("Active Codex login changed".into());
    }
    // Never recurse. Delete only the inspected files and leave the index last.
    receipts.sort_by_key(|(path, _, _)| path.ends_with("profiles.json"));
    for (path, held, raw) in receipts {
        plain(dir, true)?;
        if !held.remove_if_unchanged(&path, &raw).unwrap_or(false) {
            return Err("Backup cleanup stopped".into());
        }
    }
    fs::remove_dir(dir).map_err(|_| "Could not remove the empty backup directory".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::make_paths;
    use serde_json::json;

    fn fixture() -> (tempfile::TempDir, Paths, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let paths = make_paths(temp.path());
        crate::ensure_paths(&paths).unwrap();
        let saved = paths.profiles.join("work.json");
        let raw = json!({"auth_mode":"apikey","OPENAI_API_KEY":"sk-synthetic-case"}).to_string();
        fs::write(&saved, &raw).unwrap();
        fs::write(&paths.auth, raw).unwrap();
        let mut index = ProfilesIndex {
            version: 3,
            ..Default::default()
        };
        update_profiles_index_entry(
            &mut index,
            "work",
            Some(&read_tokens(&saved).unwrap()),
            Some("office".into()),
        );
        write_profiles_index(&paths, &index).unwrap();
        (temp, paths, saved)
    }

    fn legacy(paths: &Paths) -> PathBuf {
        let old = fs::read(&paths.profiles_index).unwrap();
        open_profiles_index(paths).unwrap();
        let dir = paths.profiles.join(format!(
            "{LEGACY_PREFIX}{}",
            jiff::Timestamp::now().as_nanosecond()
        ));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("profiles.json"), old).unwrap();
        dir
    }

    #[test]
    fn legacy_backup_removed_only_for_a_matching_store() {
        let (_tmp, paths, _saved) = fixture();
        let dir = legacy(&paths);
        let current = fs::read(&paths.profiles_index).unwrap();
        let active = fs::read(&paths.auth).unwrap();
        let supported = fs::metadata(&dir).unwrap().created().is_ok();
        open_profiles_index(&paths).unwrap();
        assert_eq!(dir.exists(), !supported);
        assert_eq!(fs::read(&paths.profiles_index).unwrap(), current);
        assert_eq!(fs::read(&paths.auth).unwrap(), active);
    }

    #[test]
    fn preserve_uncertain_legacy_backups_and_unrelated_files() {
        for case in [
            "extra", "missing", "changed", "invalid", "label", "foreign", "name", "time", "nested",
        ] {
            let (_tmp, paths, saved) = fixture();
            let mut dir = legacy(&paths);
            match case {
                "extra" => fs::write(dir.join("notes.txt"), "mine").unwrap(),
                "missing" => fs::remove_file(saved).unwrap(),
                "changed" => fs::write(saved, r#"{"OPENAI_API_KEY":"sk-synthetic-new"}"#).unwrap(),
                "invalid" => fs::write(saved, "{").unwrap(),
                "foreign" => fs::write(
                    dir.join("profiles.json"),
                    r#"{"version":3,"profiles":{"work":{}},"other":1}"#,
                )
                .unwrap(),
                "label" => {
                    let mut index = read_profiles_index(&paths).unwrap();
                    index.profiles.get_mut("work").unwrap().label = Some("new-label".into());
                    write_profiles_index(&paths, &index).unwrap();
                }
                "name" | "time" => {
                    let target = paths.profiles.join(if case == "name" {
                        "backup-before-v4-mine"
                    } else {
                        "backup-before-v4-1600000000000000000"
                    });
                    fs::rename(dir, &target).unwrap();
                    dir = target;
                }
                "nested" => fs::create_dir(dir.join("work.json")).unwrap(),
                _ => unreachable!(),
            }
            let original = fs::read(dir.join("profiles.json")).unwrap();
            open_profiles_index(&paths).unwrap();
            assert_eq!(
                fs::read(dir.join("profiles.json")).unwrap(),
                original,
                "{case}"
            );
            if case == "extra" {
                assert_eq!(fs::read(dir.join("notes.txt")).unwrap(), b"mine");
            }
        }
    }

    #[test]
    fn changed_active_login_prevents_removal() {
        let (_tmp, paths, _saved) = fixture();
        let dir = legacy(&paths);
        let active = fs::read(&paths.auth).unwrap();
        fs::write(&paths.auth, r#"{"OPENAI_API_KEY":"sk-synthetic-other"}"#).unwrap();
        assert!(verify_and_remove(&paths, &dir, Some(&active), None).is_err());
        assert!(dir.join("profiles.json").is_file());
    }

    #[test]
    fn keep_backup_if_it_contains_the_only_copy_of_an_inactive_login() {
        let (_tmp, paths, saved) = fixture();
        let mut doc: Value = serde_json::from_slice(&fs::read(&saved).unwrap()).unwrap();
        doc["other_sessions"] = json!([{"tokens":{"access_token":"synthetic-unique"}}]);
        let raw = doc.to_string();
        fs::write(&saved, &raw).unwrap();
        let old = fs::read(&paths.profiles_index).unwrap();
        open_profiles_index(&paths).unwrap();
        open_profiles_index(&paths).unwrap();
        let backup = fs::read_dir(&paths.profiles)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .find(|p| p.is_dir())
            .unwrap();
        assert_eq!(fs::read(backup.join("profiles.json")).unwrap(), old);
        assert_eq!(fs::read(backup.join("work.json")).unwrap(), raw.as_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&backup).unwrap().permissions().mode() & 0o077,
                0
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_backup_files_are_never_removed() {
        let (_tmp, paths, _saved) = fixture();
        let dir = legacy(&paths);
        let outside = paths.codex.join("outside");
        fs::rename(dir.join("profiles.json"), &outside).unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("profiles.json")).unwrap();
        open_profiles_index(&paths).unwrap();
        assert!(outside.exists() && dir.join("profiles.json").is_symlink());
    }
}
