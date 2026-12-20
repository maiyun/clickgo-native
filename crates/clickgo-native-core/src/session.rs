use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use url::Url;
use uuid::Uuid;

use crate::error::{NativeError, NativeResult};
use crate::manifest::{Manifest, validate_app_id};
use crate::permission::{EffectivePolicy, PermissionRule, Policy, ScopeVars, action_matches};

/// Kind of long-lived resource owned by a session, reclaimed automatically when the task ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HandleKind {
    Watch,
    Db,
    Ws,
    TcpClient,
    TcpListener,
    Transfer,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OwnedHandle {
    pub kind: HandleKind,
    pub id: String,
}

/// Snapshot returned to Boot when a `.cga` task session is registered.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisteredSession {
    pub session_token: String,
    pub task_id: String,
    pub app_id: String,
    pub granted: Vec<PermissionRule>,
    pub pending: Vec<PermissionRule>,
}

struct SessionEntry {
    task_id: String,
    app_id: String,
    is_boot: bool,
    policy: EffectivePolicy,
    handles: HashSet<OwnedHandle>,
}

/// Read-only authorization guard passed to built-in and custom Rust command handlers.
#[derive(Debug, Clone)]
pub struct AuthGuard {
    pub task_id: String,
    pub app_id: String,
    pub is_boot: bool,
    policy: EffectivePolicy,
}

impl AuthGuard {
    pub fn check(&self, action: &str) -> NativeResult<()> {
        self.policy.check_action(action)
    }

    pub fn check_path(&self, action: &str, path: &Path) -> NativeResult<PathBuf> {
        self.policy.check_path(action, path)
    }

    pub fn check_url(&self, action: &str, url: &str) -> NativeResult<Url> {
        self.policy.check_url(action, url)
    }

    pub fn check_host(&self, action: &str, host: &str) -> NativeResult<()> {
        self.policy.check_host(action, host)
    }

    pub fn check_resource(&self, action: &str, resource: &str) -> NativeResult<()> {
        self.policy.check_resource(action, resource)
    }

    pub fn require_boot(&self) -> NativeResult<()> {
        if self.is_boot {
            Ok(())
        } else {
            Err(NativeError::PermissionDenied("host.boot".into()))
        }
    }
}

/// Host-side session registry enforcing the trust chain:
/// Host Policy Ceiling ∩ (Pre-grant ∪ Approved Dynamic Grants ∪ User-Gesture Paths).
#[derive(Clone)]
pub struct SessionManager {
    inner: Arc<RwLock<SessionState>>,
}

struct SessionState {
    boot_token: String,
    manifest: Manifest,
    ceiling: Policy,
    vars: ScopeVars,
    sessions: HashMap<String, SessionEntry>,
    task_to_token: HashMap<String, String>,
}

impl SessionManager {
    pub fn new(manifest: Manifest, vars: ScopeVars) -> NativeResult<Self> {
        let ceiling = Policy::compile(manifest.permissions.clone(), vars.clone())?;
        let boot_token = format!("boot_{}", Uuid::new_v4().simple());

        let mut sessions = HashMap::new();
        let mut task_to_token = HashMap::new();

        // Register the trusted Boot session itself with the host ceiling policy.
        let boot_policy = EffectivePolicy::new(ceiling.clone(), ceiling.clone());
        sessions.insert(
            boot_token.clone(),
            SessionEntry {
                task_id: "__boot__".into(),
                app_id: manifest.id.clone(),
                is_boot: true,
                policy: boot_policy,
                handles: HashSet::new(),
            },
        );
        task_to_token.insert("__boot__".into(), boot_token.clone());

        Ok(Self {
            inner: Arc::new(RwLock::new(SessionState {
                boot_token,
                manifest,
                ceiling,
                vars,
                sessions,
                task_to_token,
            })),
        })
    }

    pub fn boot_token(&self) -> String {
        self.inner.read().unwrap().boot_token.clone()
    }

    pub fn manifest(&self) -> Manifest {
        self.inner.read().unwrap().manifest.clone()
    }

    /// Register a `.cga` task session using either `boot_token` or a `root`-authorized parent session.
    /// Pre-granted permissions within host ceiling take effect immediately; remaining requested
    /// permissions are returned in `pending` for optional interactive approval.
    /// Also returns any handles evicted from a replaced session with the same `task_id`.
    pub fn register_task(
        &self,
        caller_token: &str,
        task_id: String,
        app_id: String,
        requested: Vec<PermissionRule>,
    ) -> NativeResult<(RegisteredSession, Vec<OwnedHandle>)> {
        validate_app_id(&app_id)?;
        if task_id.trim().is_empty() || task_id == "__boot__" {
            return Err(NativeError::InvalidParam("invalid taskId".into()));
        }

        let mut state = self.inner.write().unwrap();
        let authorized = if caller_token == state.boot_token {
            true
        } else {
            state
                .sessions
                .get(caller_token)
                .is_some_and(|caller| caller.policy.check_action("host.session.register").is_ok())
        };
        if !authorized {
            return Err(NativeError::PermissionDenied("host.session.register".into()));
        }

        // Remove any stale session for the same task_id and return its handles for cleanup.
        let mut evicted_handles = Vec::new();
        if let Some(old_token) = state.task_to_token.remove(&task_id)
            && let Some(old_entry) = state.sessions.remove(&old_token)
        {
            evicted_handles.extend(old_entry.handles);
        }

        let pregrant_rules = state.manifest.pregrant_for(&app_id);
        let pregrant_policy = Policy::compile(pregrant_rules.clone(), state.vars.clone())?;

        let mut granted_rules = Vec::new();
        let mut pending_rules = Vec::new();

        if requested.is_empty() {
            // If caller did not specify a subset, grant the pre-granted rules directly.
            granted_rules = pregrant_rules;
        } else {
            for rule in requested {
                match &rule {
                    PermissionRule::Deny { .. } => {
                        granted_rules.push(rule);
                    }
                    PermissionRule::AllowShort(action)
                    | PermissionRule::Allow { allow: action, .. } => {
                        let pregrant_allows_action = pregrant_policy.check_action(action).is_ok()
                            || action == "root" && pregrant_policy.check_action("*").is_ok();
                        let ceiling_allows_action = state.ceiling.check_action(action).is_ok()
                            || action == "root" && state.ceiling.check_action("*").is_ok();
                        if pregrant_allows_action {
                            // Even when auto-granted, `pregrant_policy` is enforced as a hard cap
                            // on `granted_rules` so a task cannot widen a scoped pregrant rule.
                            granted_rules.push(rule.clone());
                            let req_is_unscoped = matches!(
                                &rule,
                                PermissionRule::AllowShort(_)
                                    | PermissionRule::Allow { scope: None, .. }
                            );
                            if req_is_unscoped
                                && !pregrant_policy.has_unscoped_allow_without_deny(action)
                                && ceiling_allows_action
                            {
                                pending_rules.push(rule);
                            }
                        } else if action == "root" || action == "*" || action.ends_with(".*") {
                            // Wildcard/root request (e.g. ClickGo's default `permissions: ['root']`)
                            // against a least-privilege manifest grants the matching subset of
                            // `pregrant_rules`, still strictly bounded by `ceiling ∩ pregrant_cap`.
                            let mut matched_any = false;
                            for pg in &pregrant_rules {
                                let pg_action = match pg {
                                    PermissionRule::AllowShort(a)
                                    | PermissionRule::Allow { allow: a, .. } => Some(a.as_str()),
                                    PermissionRule::Deny { .. } => None,
                                };
                                if let Some(a) = pg_action
                                    && action_matches(action, a)
                                {
                                    granted_rules.push(pg.clone());
                                    matched_any = true;
                                }
                            }
                            if !matched_any && ceiling_allows_action {
                                pending_rules.push(rule);
                            }
                        } else if ceiling_allows_action {
                            pending_rules.push(rule);
                        }
                        // Requests outside host ceiling are silently excluded (hard denied).
                    }
                }
            }
        }

        let granted_policy = Policy::compile(granted_rules.clone(), state.vars.clone())?;
        let effective =
            EffectivePolicy::with_pregrant_cap(state.ceiling.clone(), pregrant_policy, granted_policy);
        let session_token = format!("cg_{}", Uuid::new_v4().simple());

        state.sessions.insert(
            session_token.clone(),
            SessionEntry {
                task_id: task_id.clone(),
                app_id: app_id.clone(),
                is_boot: false,
                policy: effective,
                handles: HashSet::new(),
            },
        );
        state
            .task_to_token
            .insert(task_id.clone(), session_token.clone());

        Ok((
            RegisteredSession {
                session_token,
                task_id,
                app_id,
                granted: granted_rules,
                pending: pending_rules,
            },
            evicted_handles,
        ))
    }

    /// Resolve a session token into an authorization guard.
    pub fn authenticate(&self, session_token: &str) -> NativeResult<AuthGuard> {
        let state = self.inner.read().unwrap();
        let entry = state
            .sessions
            .get(session_token)
            .ok_or(NativeError::InvalidSession)?;
        Ok(AuthGuard {
            task_id: entry.task_id.clone(),
            app_id: entry.app_id.clone(),
            is_boot: entry.is_boot,
            policy: entry.policy.clone(),
        })
    }

    /// Append dynamically approved permission rules to a live session (still bounded by host ceiling).
    pub fn grant_rules(
        &self,
        session_token: &str,
        rules: Vec<PermissionRule>,
    ) -> NativeResult<Vec<PermissionRule>> {
        let mut state = self.inner.write().unwrap();
        let entry = state
            .sessions
            .get_mut(session_token)
            .ok_or(NativeError::InvalidSession)?;
        entry.policy.grant(rules)?;
        Ok(entry.policy.granted_rules())
    }

    /// Grant temporary user-gesture access to a path selected via native dialog or dropped onto the window.
    pub fn grant_user_path(
        &self,
        session_token: &str,
        path: &Path,
        allow_write: bool,
    ) -> NativeResult<()> {
        let mut state = self.inner.write().unwrap();
        let entry = state
            .sessions
            .get_mut(session_token)
            .ok_or(NativeError::InvalidSession)?;
        entry.policy.grant_user_path(path, allow_write)
    }

    /// Verify that a long-lived resource handle belongs to the calling session.
    pub fn assert_owns_handle(
        &self,
        session_token: &str,
        kind: HandleKind,
        id: &str,
    ) -> NativeResult<()> {
        let state = self.inner.read().unwrap();
        let entry = state
            .sessions
            .get(session_token)
            .ok_or(NativeError::InvalidSession)?;
        let owned = OwnedHandle {
            kind,
            id: id.to_string(),
        };
        if entry.handles.contains(&owned) {
            Ok(())
        } else {
            Err(NativeError::PermissionDenied(format!(
                "handle `{id}` is not owned by session `{}`",
                entry.task_id
            )))
        }
    }

    /// Track a newly opened long-lived resource handle under the owning session.
    pub fn track_handle(&self, session_token: &str, kind: HandleKind, id: String) {
        let mut state = self.inner.write().unwrap();
        if let Some(entry) = state.sessions.get_mut(session_token) {
            entry.handles.insert(OwnedHandle { kind, id });
        }
    }

    /// Untrack a closed handle.
    pub fn untrack_handle(&self, session_token: &str, kind: HandleKind, id: &str) {
        let mut state = self.inner.write().unwrap();
        if let Some(entry) = state.sessions.get_mut(session_token) {
            entry.handles.remove(&OwnedHandle {
                kind,
                id: id.to_string(),
            });
        }
    }

    /// Unregister a task session and return all still-open resource handles for automatic cleanup.
    pub fn unregister_task(&self, caller_token: &str, task_id: &str) -> NativeResult<Vec<OwnedHandle>> {
        if task_id == "__boot__" {
            return Err(NativeError::PermissionDenied("cannot unregister boot session".into()));
        }
        let mut state = self.inner.write().unwrap();
        let authorized = if caller_token == state.boot_token {
            true
        } else {
            state.sessions.get(caller_token).is_some_and(|caller| {
                caller.policy.check_action("host.session.unregister").is_ok()
            })
        };
        if !authorized {
            return Err(NativeError::PermissionDenied("host.session.unregister".into()));
        }
        if let Some(token) = state.task_to_token.remove(task_id)
            && let Some(entry) = state.sessions.remove(&token)
        {
            return Ok(entry.handles.into_iter().collect());
        }
        Ok(Vec::new())
    }

    /// Reclaim all non-boot sessions and return their handles (used when WebView reloads or closes).
    pub fn clear_webview_sessions(&self) -> Vec<OwnedHandle> {
        let mut state = self.inner.write().unwrap();
        let mut leaked = Vec::new();
        let tokens: Vec<String> = state
            .sessions
            .iter()
            .filter(|(_, e)| !e.is_boot)
            .map(|(t, _)| t.clone())
            .collect();
        for token in tokens {
            if let Some(entry) = state.sessions.remove(&token) {
                state.task_to_token.remove(&entry.task_id);
                leaked.extend(entry.handles);
            }
        }
        // Also release any handles tracked on the boot session itself when WebView closes.
        let boot_token = state.boot_token.clone();
        if let Some(boot) = state.sessions.get_mut(&boot_token) {
            leaked.extend(boot.handles.drain());
        }
        leaked
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::{PregrantConfig, PregrantMode};

    fn test_manifest() -> Manifest {
        serde_json::from_value(serde_json::json!({
            "id": "net.maiyun.test",
            "name": "Test",
            "permissions": ["root"],
            "pregrant": PregrantConfig::Mode(PregrantMode::All)
        }))
        .unwrap()
    }

    #[test]
    fn handle_ownership_blocks_cross_session_access() {
        let vars = ScopeVars::from_system(PathBuf::from("/tmp/cg-sess-test"));
        let mgr = SessionManager::new(test_manifest(), vars).unwrap();
        let boot = mgr.boot_token();

        let (s1, _) = mgr
            .register_task(&boot, "task-a".into(), "net.maiyun.a".into(), vec![])
            .unwrap();
        let (s2, _) = mgr
            .register_task(&boot, "task-b".into(), "net.maiyun.b".into(), vec![])
            .unwrap();

        mgr.track_handle(&s1.session_token, HandleKind::Db, "db_1".into());
        assert!(
            mgr.assert_owns_handle(&s1.session_token, HandleKind::Db, "db_1")
                .is_ok()
        );
        assert!(
            mgr.assert_owns_handle(&s2.session_token, HandleKind::Db, "db_1")
                .is_err()
        );
    }

    #[test]
    fn register_task_cannot_widen_scoped_pregrant() {
        let vars = ScopeVars {
            app_data: PathBuf::from("/tmp/cg-sec-appdata"),
            documents: Some(PathBuf::from("/tmp/cg-sec-docs")),
            downloads: Some(PathBuf::from("/tmp/cg-sec-downloads")),
            temp: PathBuf::from("/tmp"),
            home: Some(PathBuf::from("/tmp/cg-sec-home")),
        };
        let manifest: Manifest = serde_json::from_value(serde_json::json!({
            "id": "net.maiyun.host",
            "name": "Host",
            "permissions": ["fs.*"],
            "pregrant": {
                "apps": {
                    "net.maiyun.plugin": [
                        {
                            "allow": "fs.read",
                            "scope": { "paths": ["$DOCUMENTS/**"] }
                        }
                    ]
                }
            }
        }))
        .unwrap();

        let mgr = SessionManager::new(manifest, vars).unwrap();
        let boot = mgr.boot_token();
        // Plugin requests unscoped `fs.read` trying to escape its `$DOCUMENTS/**` pregrant cap.
        let (reg, _) = mgr
            .register_task(
                &boot,
                "task-plugin".into(),
                "net.maiyun.plugin".into(),
                vec![PermissionRule::allow("fs.read")],
            )
            .unwrap();
        assert!(
            !reg.pending.is_empty(),
            "unscoped request wider than scoped pregrant should remain pending"
        );

        let guard = mgr.authenticate(&reg.session_token).unwrap();
        assert!(
            guard
                .check_path("fs.read", Path::new("/tmp/cg-sec-docs/report.txt"))
                .is_ok()
        );
        assert!(
            guard
                .check_path("fs.read", Path::new("/etc/passwd"))
                .is_err(),
            "plugin must NOT escape pregrant scope by requesting unscoped fs.read"
        );

        // Once explicitly approved via runtime user prompt, ceiling still allows it.
        mgr.grant_rules(&reg.session_token, vec![PermissionRule::allow("fs.read")])
            .unwrap();
        let guard_after = mgr.authenticate(&reg.session_token).unwrap();
        assert!(
            guard_after
                .check_path("fs.read", Path::new("/etc/passwd"))
                .is_ok()
        );
    }

    #[test]
    fn root_request_grants_least_privilege_pregrant_subset() {
        let vars = ScopeVars::from_system(PathBuf::from("/tmp/cg-notepad-test"));
        let manifest: Manifest = serde_json::from_value(serde_json::json!({
            "id": "net.maiyun.notepad",
            "name": "Notepad",
            "permissions": ["window.*", "system.*", "storage.app", "fs.*"],
            "pregrant": "all"
        }))
        .unwrap();

        let mgr = SessionManager::new(manifest, vars).unwrap();
        let boot = mgr.boot_token();
        let (reg, _) = mgr
            .register_task(
                &boot,
                "task-main".into(),
                "net.maiyun.notepad".into(),
                vec![PermissionRule::allow("root")],
            )
            .unwrap();
        assert!(
            !reg.granted.is_empty(),
            "requesting `root` with `pregrant: all` must grant the manifest's pregrant subset"
        );

        let guard = mgr.authenticate(&reg.session_token).unwrap();
        assert!(guard.check("window.control").is_ok());
        assert!(guard.check("window.state").is_ok());
        assert!(guard.check("storage.app").is_ok());
        assert!(
            guard.check("net.tcp.connect").is_err(),
            "host ceiling must still block permissions not declared in manifest.json"
        );
    }
}
