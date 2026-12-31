use super::*;
use serde_json::Value;

/// Only the active login belongs to a saved profile or a transfer.
pub(super) fn isolate(doc: &mut Value) -> Result<bool, String> {
    let Some(obj) = doc.as_object_mut() else {
        return Ok(false);
    };
    if let Some(other) = obj.remove("other_sessions") {
        let others = other.as_array().ok_or("Invalid linked Codex sessions")?;
        if others
            .iter()
            .any(|item| !item.is_object() || item.get("other_sessions").is_some())
        {
            return Err("Invalid linked Codex sessions. No credentials were transferred.".into());
        }
        return Ok(true);
    }
    Ok(false)
}

fn owner(doc: &Value) -> Result<(String, String), String> {
    let tokens: Tokens =
        serde_json::from_value(doc["tokens"].clone()).map_err(|_| "Invalid linked login")?;
    let user = crate::auth::login_user(&tokens)
        .ok_or("Cannot identify a linked Codex login. Switch in Codex first.")?;
    let id = doc["tokens"]["login_owner_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or(&user)
        .to_owned();
    Ok((id, user))
}

fn activate(mut current: Value, mut chosen: Value) -> Result<Value, String> {
    let Some(others) = current.get("other_sessions") else {
        return Ok(chosen);
    };
    let mut linked = others
        .as_array()
        .ok_or("Invalid linked Codex sessions")?
        .clone();
    if linked.is_empty() {
        return Ok(chosen);
    }
    isolate(&mut current)?;
    if chosen["auth_mode"] == "apikey"
        || (chosen["auth_mode"].is_null() && !chosen["OPENAI_API_KEY"].is_null())
    {
        return Err(
            "Switch in Codex first. Loading an API key would remove linked ChatGPT logins.".into(),
        );
    }
    let (selected, user) = owner(&chosen)?;
    let mut ids = HashSet::new();
    let mut found = None;
    linked.push(current);
    for (pos, login) in linked.iter().enumerate() {
        let (id, linked_user) = owner(login)?;
        if !ids.insert(id.clone()) {
            return Err("Ambiguous Codex sessions. Switch in Codex first.".into());
        }
        if id == selected {
            if linked_user != user {
                return Err("Conflicting Codex login owners.".into());
            }
            found = Some(pos);
        }
    }
    if let Some(pos) = found {
        let native = linked.remove(pos);
        if native["tokens"]["account_id"] != chosen["tokens"]["account_id"] {
            return Err(
                "This login has a different active workspace. Switch workspaces in Codex first."
                    .into(),
            );
        }
        // The linked login may have rotated since this profile was saved.
        chosen = native;
    }
    chosen["other_sessions"] = Value::Array(linked);
    Ok(chosen)
}

pub(super) fn transfer(source: &Path, dest: &Path, loading: bool) -> Result<(), String> {
    crate::common::copy_atomic(source, dest, |bytes| {
        let mut doc: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let mut changed = isolate(&mut doc)?;
        if loading {
            match fs::read(dest) {
                Ok(raw) => {
                    if let Ok(current) = serde_json::from_slice::<Value>(&raw)
                        && current.get("other_sessions").is_some()
                    {
                        doc = activate(current, doc)?;
                        changed = true;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        if changed {
            Ok(serde_json::to_vec_pretty(&doc).unwrap())
        } else {
            Ok(bytes)
        }
    })
}

/// Called under profiles.lock. Preflight the entire conversion, then back up
/// only files which will change. The index is the last commit, so retries
/// after an interruption can finish without reintroducing inactive logins.
pub(super) fn migrate(
    paths: &Paths,
    index: &mut ProfilesIndex,
    original: &str,
) -> Result<(), String> {
    if index.version > PROFILES_INDEX_VERSION {
        return Err("Newer profile store detected. Update codex-profiles before writing.".into());
    }
    if index.version == PROFILES_INDEX_VERSION && !has_legacy_schema(original) {
        return Ok(());
    }
    let mut edits = Vec::new();
    for path in profile_files(&paths.profiles)? {
        let Some(id) = profile_id_from_path(&path) else {
            continue;
        };
        let raw = fs::read(&path).map_err(|e| e.to_string())?;
        let Ok(mut value) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        if let Ok(tokens) = read_tokens(&path) {
            update_profiles_index_entry(index, &id, Some(&tokens), None);
        }
        if isolate(&mut value)? {
            if path.is_symlink() || read_tokens(&path).is_err() {
                return Err(
                    "Cannot safely migrate this linked profile. Check saved logins.".into(),
                );
            }
            edits.push((path, raw, serde_json::to_vec_pretty(&value).unwrap()));
        }
    }
    let dir = &mut fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    let backup = paths.profiles.join(format!(
        "backup-before-v4-{}",
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    dir.create(&backup)
        .map_err(|e| format!("Cannot create migration backup: {e}"))?;
    let save = |name: &Path, bytes: &[u8]| {
        crate::common::write_atomic_private(&backup.join(name.file_name().unwrap()), bytes)
    };
    save(&paths.profiles_index, original.as_bytes())?;
    for (path, raw, _) in &edits {
        save(path, raw)?;
    }
    for (path, raw, new) in &edits {
        if fs::read(path).map_err(|e| e.to_string())? != *raw {
            return Err(AUTH_ERR_REFRESH_STATE_CHANGED.into());
        }
        crate::common::write_atomic_private(path, new)?;
    }
    index.version = PROFILES_INDEX_VERSION;
    write_profiles_index(paths, index)?;
    eprintln!(
        "Migrated saved profiles. Private backup in {}",
        backup.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use serde_json::json;

    fn login(user: &str, workspace: &str) -> Value {
        let payload = json!({"email":"test@example.invalid","https://api.openai.com/auth":{
            "chatgpt_user_id":user,"chatgpt_account_id":"old","chatgpt_plan_type":"plus"}});
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(payload.to_string());
        json!({"auth_mode":"chatgpt","tokens":{"account_id":workspace,"login_owner_id":user,
        "id_token":format!("test.{encoded}.test"),"access_token":"synthetic","refresh_token":format!("fake-{user}")}})
    }

    fn setup() -> (tempfile::TempDir, Paths) {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::test_utils::make_paths(dir.path());
        crate::ensure_paths(&paths).unwrap();
        (dir, paths)
    }

    #[test]
    fn migration_is_private_idempotent_and_preserves_labels() {
        let (_dir, paths) = setup();
        let index =
            json!({"version":3,"profiles":{"old":{"label":"work","workspace_or_org_id":"old"}}});
        let mut a = login("a", "new");
        a["other_sessions"] = json!([login("b", "other")]);
        let file = paths.profiles.join("old.json");
        fs::write(&file, a.to_string()).unwrap();
        fs::write(&paths.profiles_index, index.to_string()).unwrap();
        fs::write(&paths.auth, a.to_string()).unwrap();
        let result = read_profiles_index(&paths).unwrap();
        assert_eq!(result.version, 4);
        assert_eq!(
            result.profiles["old"].workspace_or_org_id.as_deref(),
            Some("new")
        );
        assert_eq!(result.profiles["old"].label.as_deref(), Some("work"));
        assert_eq!(fs::read_to_string(&paths.auth).unwrap(), a.to_string());
        assert!(!fs::read_to_string(&file).unwrap().contains("fake-b"));
        read_profiles_index(&paths).unwrap();
        let backups: Vec<_> = fs::read_dir(&paths.profiles)
            .unwrap()
            .flatten()
            .filter(|f| f.path().is_dir())
            .collect();
        assert_eq!(backups.len(), 1);
        let dir = backups[0].path();
        assert_eq!(
            fs::read_to_string(dir.join("old.json")).unwrap(),
            a.to_string()
        );
        assert_eq!(
            fs::read_to_string(dir.join("profiles.json")).unwrap(),
            index.to_string()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(&dir).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn unsafe_migration_leaves_store_intact() {
        let (_dir, paths) = setup();
        let file = paths.profiles.join("bad.json");
        let mut doc = login("a", "one");
        doc["other_sessions"] = json!({"unexpected":true});
        fs::write(&file, doc.to_string()).unwrap();
        for version in [3, 99] {
            let index = json!({"version":version}).to_string();
            fs::write(&paths.profiles_index, &index).unwrap();
            assert!(read_profiles_index(&paths).is_err());
            assert_eq!(fs::read_to_string(&file).unwrap(), doc.to_string());
            assert_eq!(fs::read_to_string(&paths.profiles_index).unwrap(), index);
        }
    }

    #[test]
    fn linked_login_uses_current_grant_and_preserves_others() {
        let mut a = login("a", "one");
        let mut b = login("b", "two");
        b["tokens"]["refresh_token"] = json!("rotated");
        a["other_sessions"] = json!([b, login("c", "three")]);
        let switched = activate(a.clone(), login("b", "two")).unwrap();
        assert_eq!(switched["tokens"]["refresh_token"], "rotated");
        assert_eq!(
            switched["other_sessions"],
            json!([login("c", "three"), login("a", "one")])
        );
        assert!(activate(a.clone(), login("b", "wrong")).is_err());
        assert!(activate(a.clone(), json!({"OPENAI_API_KEY":"fake"})).is_err());
        a["other_sessions"] = json!([login("a", "one")]);
        assert!(activate(a, login("b", "two")).is_err());
    }

    #[test]
    fn save_and_export_isolate_even_without_an_index() {
        let (_dir, paths) = setup();
        let mut a = login("a", "one");
        a["other_sessions"] = json!([login("b", "two")]);
        fs::write(&paths.auth, a.to_string()).unwrap();
        save_profile(&paths, Some("work".into()), true).unwrap();
        let saved = profile_files(&paths.profiles).unwrap().pop().unwrap();
        assert!(!fs::read_to_string(&saved).unwrap().contains("fake-b"));
        fs::write(saved, a.to_string()).unwrap();
        let output = paths.codex.join("bundle.json");
        export_profiles(&paths, Some("work".into()), vec![], output.clone(), true).unwrap();
        assert!(!fs::read_to_string(output).unwrap().contains("fake-b"));
        let imported = prepare_import_profile(ExportedProfile {
            id: "test".into(),
            label: None,
            contents: a,
        })
        .unwrap();
        assert!(
            !String::from_utf8(imported.contents)
                .unwrap()
                .contains("fake-b")
        );
        fs::write(&paths.auth, login("a", "two").to_string()).unwrap();
        save_profile(&paths, Some("second".into()), true).unwrap();
        let index = read_profiles_index(&paths).unwrap();
        assert_eq!(index.profiles.len(), 2);
        assert_eq!(labels_from_index(&index).len(), 2);
    }
}
