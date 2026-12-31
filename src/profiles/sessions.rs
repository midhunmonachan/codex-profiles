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
    linked.push(current);
    if let Some(pos) = matching_login(&linked, &chosen)? {
        // The linked login may have rotated since this profile was saved.
        chosen = linked.remove(pos);
    }
    chosen["other_sessions"] = Value::Array(linked);
    Ok(chosen)
}

fn matching_login(linked: &[Value], chosen: &Value) -> Result<Option<usize>, String> {
    let (selected, user) = owner(chosen)?;
    let mut ids = HashSet::new();
    let mut found = None;
    for (pos, login) in linked.iter().enumerate() {
        let (id, linked_user) = owner(login)?;
        if !ids.insert(id.clone()) {
            return Err("Ambiguous Codex sessions. Switch in Codex first.".into());
        }
        if id == selected {
            if linked_user != user
                || login["tokens"]["account_id"] != chosen["tokens"]["account_id"]
            {
                return Err("Conflicting owner or workspace. Switch in Codex first.".into());
            }
            found = Some(pos);
        }
    }
    Ok(found)
}

pub(super) fn save(source: &Path, dest: &Path) -> Result<(), String> {
    crate::common::copy_atomic(source, dest, isolated_bytes)
}

fn isolated_bytes(bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    let mut doc: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if isolate(&mut doc)? {
        Ok(serde_json::to_vec_pretty(&doc).unwrap())
    } else {
        Ok(bytes)
    }
}

pub(super) fn load(source: &Path, dest: &Path) -> Result<(), String> {
    crate::common::copy_atomic(source, dest, |bytes| {
        let Some((_, current)) = native_document(dest)? else {
            return isolated_bytes(bytes);
        };
        if current.get("other_sessions").is_none() {
            return isolated_bytes(bytes);
        }
        let mut chosen: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        isolate(&mut chosen)?;
        Ok(serde_json::to_vec_pretty(&activate(current, chosen)?).unwrap())
    })
    .map_err(|err| {
        crate::msg3(
            PROFILE_ERR_COPY_CONTEXT,
            PROFILE_COPY_CONTEXT_LOAD,
            dest.display(),
            err,
        )
    })
}

fn native_document(path: &Path) -> Result<Option<(Vec<u8>, Value)>, String> {
    let bytes = match fs::read(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.to_string()),
    };
    let doc = serde_json::from_slice(&bytes).map_err(
        |_| "Cannot read the existing Codex login. Recover auth.json or sign in again first.",
    )?;
    Ok(Some((bytes, doc)))
}

/// The native login owns the rotating grant. Commit it first, then mirror
/// just that login into the selected saved profile. Never lock across HTTP.
pub(super) fn refresh_linked(
    paths: &Paths,
    file: &Path,
    tokens: &mut Tokens,
) -> Result<bool, String> {
    let Some((original, mut doc)) = native_document(&paths.auth)? else {
        return Ok(false);
    };
    let Some(others) = doc.get_mut("other_sessions") else {
        return Ok(false);
    };
    let linked = others
        .as_array_mut()
        .ok_or("Invalid linked Codex sessions")?;
    if linked.is_empty() {
        return Ok(false);
    }
    ensure_file_auth_store(&paths.auth)?;
    let saved = fs::read(file).map_err(|e| e.to_string())?;
    let chosen: Value = serde_json::from_slice(&saved).map_err(|e| e.to_string())?;
    if crate::auth::document_tokens(file, &chosen)? != *tokens {
        return Err(AUTH_ERR_REFRESH_STATE_CHANGED.into());
    }
    let Some(pos) = matching_login(linked, &chosen)? else {
        return Ok(false);
    };
    let login = &mut linked[pos];
    if login.get("other_sessions").is_some() {
        return Err("Nested linked logins cannot be refreshed safely.".into());
    }
    let native = crate::auth::document_tokens(&paths.auth, login)?;
    let needs_refresh = native == *tokens;
    if needs_refresh {
        crate::auth::refresh_linked_grant(&paths.auth, login, &native)?;
    }
    let updated = crate::auth::document_tokens(&paths.auth, login)?;
    if updated.access_token.is_none() || owner(login)? != owner(&chosen)? {
        return Err(AUTH_ERR_REFRESH_STATE_CHANGED.into());
    }
    let mirror = serde_json::to_vec_pretty(login).unwrap();
    let _commit = crate::auth::lock_auth(&paths.auth)?;
    ensure_file_auth_store(&paths.auth)?;
    if fs::read(&paths.auth).ok().as_ref() != Some(&original)
        || fs::read(file).ok().as_ref() != Some(&saved)
    {
        return Err(AUTH_ERR_REFRESH_STATE_CHANGED.into());
    }
    if needs_refresh {
        crate::common::write_atomic_private(
            &paths.auth,
            &serde_json::to_vec_pretty(&doc).unwrap(),
        )?;
    }
    crate::common::write_atomic_private(file, &mirror)?;
    *tokens = updated;
    Ok(true)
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
    fn verified_migration_cleans_up_and_preserves_labels() {
        let (_dir, paths) = setup();
        let index =
            json!({"version":3,"profiles":{"old":{"label":"work","workspace_or_org_id":"old"}}});
        let mut a = login("a", "new");
        a["other_sessions"] = json!([login("b", "other")]);
        let file = paths.profiles.join("old.json");
        fs::write(&file, a.to_string()).unwrap();
        fs::write(&paths.profiles_index, index.to_string()).unwrap();
        fs::write(&paths.auth, a.to_string()).unwrap();
        let result = open_profiles_index(&paths).unwrap();
        assert_eq!(result.version, 4);
        assert_eq!(
            result.profiles["old"].workspace_or_org_id.as_deref(),
            Some("new")
        );
        assert_eq!(result.profiles["old"].label.as_deref(), Some("work"));
        assert_eq!(fs::read_to_string(&paths.auth).unwrap(), a.to_string());
        assert!(!fs::read_to_string(&file).unwrap().contains("fake-b"));
        open_profiles_index(&paths).unwrap();
        let backups: Vec<_> = fs::read_dir(&paths.profiles)
            .unwrap()
            .flatten()
            .filter(|f| f.path().is_dir())
            .collect();
        assert!(backups.is_empty());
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
            assert!(open_profiles_index(&paths).is_err());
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

    #[test]
    fn migrated_label_and_id_survive_an_unlabeled_save() {
        let (_dir, paths) = setup();
        let a = login("a", "one").to_string();
        let profile = paths.profiles.join("legacy.json");
        fs::write(&profile, &a).unwrap();
        fs::write(&paths.auth, &a).unwrap();
        fs::write(
            &paths.profiles_index,
            r#"{"version":3,"profiles":{"legacy":{"label":"work"}}}"#,
        )
        .unwrap();
        list_profiles(&paths, true, false).unwrap();
        save_profile(&paths, None, true).unwrap();
        let index = read_profiles_index(&paths).unwrap();
        assert_eq!(
            labels_from_index(&index).get("work").map(String::as_str),
            Some("legacy")
        );
        assert!(profile.is_file());
        assert_eq!(profile_files(&paths.profiles).unwrap().len(), 1);
    }

    #[test]
    fn damaged_active_login_is_never_replaced() {
        let (_dir, paths) = setup();
        fs::write(&paths.auth, login("a", "one").to_string()).unwrap();
        save_profile(&paths, Some("work".into()), true).unwrap();
        for raw in [r#"{"tokens":{"#, "null", "{}", r#"{"tokens":{}}"#] {
            for force in [false, true] {
                fs::write(&paths.auth, raw).unwrap();
                assert!(
                    load_profile(&paths, Some("work".into()), None, force, false, true).is_err()
                );
                assert_eq!(fs::read_to_string(&paths.auth).unwrap(), raw);
            }
        }
        fs::remove_file(&paths.auth).unwrap();
        load_profile(&paths, Some("work".into()), None, false, false, true).unwrap();
    }

    #[test]
    fn failed_upgrade_blocks_status_before_usage_or_refresh() {
        let (_dir, paths) = setup();
        fs::write(
            paths.codex.join("config.toml"),
            "chatgpt_base_url = 'http://127.0.0.1:1'",
        )
        .unwrap();
        let file = paths.profiles.join("old.json");
        let mut doc = login("a", "one");
        doc["other_sessions"] = json!({"wrong":true});
        fs::write(&file, doc.to_string()).unwrap();
        for version in [3, 99] {
            let raw = json!({"version":version,"profiles":{"old":{"label":"work"}}}).to_string();
            fs::write(&paths.profiles_index, &raw).unwrap();
            for (all, id) in [(true, None), (false, None), (false, Some("old".into()))] {
                assert!(status_profiles(&paths, all, false, None, id, true).is_err());
            }
            assert_eq!(fs::read_to_string(&file).unwrap(), doc.to_string());
            assert_eq!(fs::read_to_string(&paths.profiles_index).unwrap(), raw);
        }
    }

    #[test]
    fn refreshed_inactive_login_survives_load() {
        use crate::test_utils::{ENV_MUTEX, http_ok_response, set_env_guard, spawn_server};
        let (_dir, paths) = setup();
        let mut a = login("a", "one");
        let b = login("b", "two");
        let c = login("c", "three");
        fs::write(&paths.auth, b.to_string()).unwrap();
        save_profile(&paths, Some("second".into()), true).unwrap();
        let file = profile_files(&paths.profiles).unwrap().pop().unwrap();
        a["other_sessions"] = json!([b, c]);
        fs::write(&paths.auth, a.to_string()).unwrap();
        let mut tokens = read_tokens(&file).unwrap();
        {
            let _guard = ENV_MUTEX.lock().unwrap();
            let url = spawn_server(http_ok_response(
                r#"{"access_token":"fresh","refresh_token":"rotated"}"#,
                "application/json",
            ));
            let _env = set_env_guard("CODEX_REFRESH_TOKEN_URL_OVERRIDE", Some(&url));
            refresh_profile_tokens_for_status(&file, &mut tokens).unwrap();
        }
        let read = |path: &Path| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
        let native = read(&paths.auth);
        assert_eq!(native["tokens"], a["tokens"]);
        assert_eq!(native["other_sessions"][1], c);
        assert_eq!(
            native["other_sessions"][0]["tokens"]["refresh_token"],
            "rotated"
        );
        assert_eq!(read(&file)["tokens"]["refresh_token"], "rotated");
        // A stale saved copy must adopt a newer native rotation without
        // attempting another refresh or rewriting the linked accounts.
        fs::write(&file, b.to_string()).unwrap();
        let mut stale = read_tokens(&file).unwrap();
        let before = fs::read(&paths.auth).unwrap();
        refresh_profile_tokens_for_status(&file, &mut stale).unwrap();
        assert_eq!(stale, tokens);
        assert_eq!(fs::read(&paths.auth).unwrap(), before);
        assert_eq!(read(&file)["tokens"]["refresh_token"], "rotated");
        load_profile(&paths, Some("second".into()), None, true, false, true).unwrap();
        assert_eq!(read(&paths.auth)["tokens"]["access_token"], "fresh");
    }
}
