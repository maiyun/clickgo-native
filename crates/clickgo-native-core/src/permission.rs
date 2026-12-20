use std::path::{Component, Path, PathBuf};

use globset::{Glob, GlobMatcher};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::error::{NativeError, NativeResult};

/// Optional resource scope attached to an allow or deny permission rule.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PermissionScope {
    /// Allowed filesystem path patterns (supports $APP_DATA, $DOCUMENTS, $DOWNLOADS, $TEMP, $HOME).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Allowed HTTP/WebSocket URL glob patterns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub urls: Vec<String>,
    /// Allowed TCP/UDP host:port patterns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// Allowed custom business resource identifiers (e.g. `tenant-a/*`, `bucket:public-*`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<String>,
    /// Explicit scope exclusions that take precedence over positive scope matches.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
}

/// A single permission rule: either shorthand string (`"net.*"`, `"root"`) or structured object.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum PermissionRule {
    /// Shorthand allow rule such as `"root"`, `"*"`, `"net.*"`, or `"fs.read"`.
    AllowShort(String),
    /// Structured allow rule with optional resource scope.
    Allow {
        allow: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<PermissionScope>,
    },
    /// Structured deny rule with optional resource scope (always overrides allow).
    Deny {
        deny: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<PermissionScope>,
    },
}

impl PermissionRule {
    pub fn allow(action: impl Into<String>) -> Self {
        Self::AllowShort(action.into())
    }

    pub fn allow_scoped(action: impl Into<String>, scope: PermissionScope) -> Self {
        Self::Allow {
            allow: action.into(),
            scope: Some(scope),
        }
    }

    pub fn deny(action: impl Into<String>) -> Self {
        Self::Deny {
            deny: action.into(),
            scope: None,
        }
    }
}

/// Environment directories used to expand `$APP_DATA`, `$DOCUMENTS`, etc. in path scopes.
#[derive(Debug, Clone)]
pub struct ScopeVars {
    pub app_data: PathBuf,
    pub documents: Option<PathBuf>,
    pub downloads: Option<PathBuf>,
    pub temp: PathBuf,
    pub home: Option<PathBuf>,
}

impl ScopeVars {
    pub fn from_system(app_data: PathBuf) -> Self {
        Self {
            app_data,
            documents: dirs::document_dir(),
            downloads: dirs::download_dir(),
            temp: std::env::temp_dir(),
            home: dirs::home_dir(),
        }
    }

    pub fn expand_pattern(&self, pattern: &str) -> String {
        let mut expanded = pattern.to_string();
        let replacements: [(&str, Option<&Path>); 5] = [
            ("$APP_DATA", Some(self.app_data.as_path())),
            ("$DOCUMENTS", self.documents.as_deref()),
            ("$DOWNLOADS", self.downloads.as_deref()),
            ("$TEMP", Some(self.temp.as_path())),
            ("$HOME", self.home.as_deref()),
        ];
        for (token, maybe_path) in replacements {
            if expanded.contains(token)
                && let Some(path) = maybe_path
            {
                let norm = normalize_for_glob(&canonical_or_lexical(path));
                expanded = expanded.replace(token, &norm);
            }
        }
        expanded.replace('\\', "/")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Effect {
    Allow,
    Deny,
}

#[derive(Debug, Clone)]
struct CompiledScope {
    paths: Vec<GlobMatcher>,
    urls: Vec<GlobMatcher>,
    hosts: Vec<GlobMatcher>,
    resources: Vec<GlobMatcher>,
    deny: Vec<GlobMatcher>,
}

#[derive(Debug, Clone)]
struct CompiledRule {
    effect: Effect,
    action: String,
    scope: Option<CompiledScope>,
}

/// Compiled policy set supporting dot-separated wildcard actions and scoped checks.
#[derive(Debug, Clone)]
pub struct Policy {
    raw_rules: Vec<PermissionRule>,
    rules: Vec<CompiledRule>,
    vars: ScopeVars,
}

impl Policy {
    pub fn compile(rules: Vec<PermissionRule>, vars: ScopeVars) -> NativeResult<Self> {
        let mut compiled = Vec::with_capacity(rules.len());
        for rule in &rules {
            compiled.push(compile_rule(rule, &vars)?);
        }
        Ok(Self {
            raw_rules: rules,
            rules: compiled,
            vars,
        })
    }

    pub fn empty(vars: ScopeVars) -> Self {
        Self {
            raw_rules: Vec::new(),
            rules: Vec::new(),
            vars,
        }
    }

    pub fn rules(&self) -> &[PermissionRule] {
        &self.raw_rules
    }

    pub fn vars(&self) -> &ScopeVars {
        &self.vars
    }

    /// Append additional rules (e.g. after runtime approval or user file picker selection).
    pub fn extend(&mut self, extra: Vec<PermissionRule>) -> NativeResult<()> {
        for rule in extra {
            let compiled = compile_rule(&rule, &self.vars)?;
            self.raw_rules.push(rule);
            self.rules.push(compiled);
        }
        Ok(())
    }

    /// Returns true if the policy has an unscoped allow covering `action` and no deny rule matching `action`.
    pub fn has_unscoped_allow_without_deny(&self, action: &str) -> bool {
        let mut unscoped_allow = false;
        for rule in &self.rules {
            if !action_matches(&rule.action, action) {
                continue;
            }
            match rule.effect {
                Effect::Deny => return false,
                Effect::Allow => {
                    if rule.scope.is_none() {
                        unscoped_allow = true;
                    }
                }
            }
        }
        unscoped_allow
    }

    /// Check whether an action is allowed without target-level scope validation.
    pub fn check_action(&self, action: &str) -> NativeResult<()> {
        let mut allowed = false;
        for rule in &self.rules {
            if !action_matches(&rule.action, action) {
                continue;
            }
            match rule.effect {
                Effect::Deny => {
                    // Unscoped deny blocks the whole action unconditionally.
                    if rule.scope.is_none() {
                        return Err(NativeError::PermissionDenied(action.to_string()));
                    }
                }
                Effect::Allow => {
                    allowed = true;
                }
            }
        }
        if allowed {
            Ok(())
        } else {
            Err(NativeError::PermissionDenied(action.to_string()))
        }
    }

    /// Check whether an action is allowed on a specific filesystem path.
    /// Automatically resolves symlinks and `..` segments to prevent path traversal.
    pub fn check_path(&self, action: &str, path: &Path) -> NativeResult<PathBuf> {
        let resolved = canonical_or_lexical(path);
        let target = normalize_for_glob(&resolved);
        self.check_target(action, &target, ScopeKind::Path)?;
        Ok(resolved)
    }

    /// Check whether an action is allowed for a URL (HTTP / WebSocket).
    pub fn check_url(&self, action: &str, raw_url: &str) -> NativeResult<Url> {
        let parsed = Url::parse(raw_url)
            .map_err(|e| NativeError::InvalidParam(format!("invalid url `{raw_url}`: {e}")))?;
        self.check_target(action, parsed.as_str(), ScopeKind::Url)?;
        Ok(parsed)
    }

    /// Check whether an action is allowed for a host:port target (TCP / UDP).
    pub fn check_host(&self, action: &str, host: &str) -> NativeResult<()> {
        if host.trim().is_empty() {
            return Err(NativeError::InvalidParam("host must not be empty".into()));
        }
        self.check_target(action, host.trim(), ScopeKind::Host)
    }

    /// Check whether an action is allowed for a custom business resource identifier.
    pub fn check_resource(&self, action: &str, resource: &str) -> NativeResult<()> {
        if resource.trim().is_empty() {
            return Err(NativeError::InvalidParam(
                "resource identifier must not be empty".into(),
            ));
        }
        self.check_target(action, resource.trim(), ScopeKind::Resource)
    }

    fn check_target(&self, action: &str, target: &str, kind: ScopeKind) -> NativeResult<()> {
        let mut allowed = false;
        let mut matched_action_but_scope_rejected = false;

        for rule in &self.rules {
            if !action_matches(&rule.action, action) {
                continue;
            }
            match rule.effect {
                Effect::Deny => {
                    let hits = match &rule.scope {
                        None => true,
                        Some(scope) => scope_matches(scope, target, kind),
                    };
                    if hits {
                        return Err(NativeError::ScopeDenied {
                            action: action.to_string(),
                            target: target.to_string(),
                        });
                    }
                }
                Effect::Allow => match &rule.scope {
                    None => {
                        allowed = true;
                    }
                    Some(scope) => {
                        if scope.deny.iter().any(|m| m.is_match(target)) {
                            return Err(NativeError::ScopeDenied {
                                action: action.to_string(),
                                target: target.to_string(),
                            });
                        }
                        if scope_matches(scope, target, kind) {
                            allowed = true;
                        } else {
                            matched_action_but_scope_rejected = true;
                        }
                    }
                },
            }
        }

        if allowed {
            Ok(())
        } else if matched_action_but_scope_rejected {
            Err(NativeError::ScopeDenied {
                action: action.to_string(),
                target: target.to_string(),
            })
        } else {
            Err(NativeError::PermissionDenied(action.to_string()))
        }
    }
}

/// Effective policy enforced for a `.cga` task:
/// Host Ceiling ∩ ((Pre-grant Cap ∩ Auto-granted Requested Rules) ∪ Dynamically Approved Rules ∪ User-Gesture Paths).
#[derive(Debug, Clone)]
pub struct EffectivePolicy {
    ceiling: Policy,
    /// Optional cap applied strictly to `granted` (auto-granted) rules so a task can never
    /// request a broader scope than what `manifest.pregrant` allows without interactive approval.
    pregrant_cap: Option<Policy>,
    granted: Policy,
    /// Rules explicitly approved at runtime via `host.permission.request` (still bounded by `ceiling`).
    approved: Policy,
    /// Temporary single-file/dir paths explicitly chosen by the user via native picker or drop.
    user_gesture_paths: Policy,
}

impl EffectivePolicy {
    pub fn new(ceiling: Policy, granted: Policy) -> Self {
        let vars = ceiling.vars().clone();
        Self {
            ceiling,
            pregrant_cap: None,
            granted,
            approved: Policy::empty(vars.clone()),
            user_gesture_paths: Policy::empty(vars),
        }
    }

    pub fn with_pregrant_cap(ceiling: Policy, pregrant_cap: Policy, granted: Policy) -> Self {
        let vars = ceiling.vars().clone();
        Self {
            ceiling,
            pregrant_cap: Some(pregrant_cap),
            granted,
            approved: Policy::empty(vars.clone()),
            user_gesture_paths: Policy::empty(vars),
        }
    }

    pub fn granted_rules(&self) -> Vec<PermissionRule> {
        let mut all = self.granted.rules().to_vec();
        all.extend(self.approved.rules().iter().cloned());
        all
    }

    pub fn grant(&mut self, rules: Vec<PermissionRule>) -> NativeResult<()> {
        self.approved.extend(rules)
    }

    /// Grant temporary access to a path explicitly picked or dropped by the user.
    /// Escapes glob metacharacters in the literal path and grants subtree access when a directory is picked.
    pub fn grant_user_path(&mut self, path: &Path, allow_write: bool) -> NativeResult<()> {
        let resolved = canonical_or_lexical(path);
        let escaped = escape_glob_literal(&normalize_for_glob(&resolved));
        let mut patterns = vec![escaped.clone()];
        if resolved.is_dir() {
            patterns.push(format!("{escaped}/**"));
        }
        let mut rules = vec![PermissionRule::allow_scoped(
            "fs.read",
            PermissionScope {
                paths: patterns.clone(),
                ..Default::default()
            },
        )];
        if allow_write {
            rules.push(PermissionRule::allow_scoped(
                "fs.write",
                PermissionScope {
                    paths: patterns,
                    ..Default::default()
                },
            ));
        }
        self.user_gesture_paths.extend(rules)
    }

    pub fn check_action(&self, action: &str) -> NativeResult<()> {
        self.ceiling.check_action(action)?;
        if self.approved.check_action(action).is_ok() {
            return Ok(());
        }
        if let Some(cap) = &self.pregrant_cap {
            cap.check_action(action)?;
        }
        self.granted.check_action(action)
    }

    pub fn check_path(&self, action: &str, path: &Path) -> NativeResult<PathBuf> {
        // If user explicitly picked/dropped this exact file, allow unless host explicitly denied it.
        if let Ok(resolved) = self.user_gesture_paths.check_path(action, path)
            && !matches!(
                self.ceiling.check_path(action, path),
                Err(NativeError::ScopeDenied { .. })
            )
        {
            return Ok(resolved);
        }
        let resolved = self.ceiling.check_path(action, path)?;
        if self.approved.check_path(action, &resolved).is_ok() {
            return Ok(resolved);
        }
        if let Some(cap) = &self.pregrant_cap {
            cap.check_path(action, &resolved)?;
        }
        self.granted.check_path(action, &resolved)?;
        Ok(resolved)
    }

    pub fn check_url(&self, action: &str, raw_url: &str) -> NativeResult<Url> {
        let parsed = self.ceiling.check_url(action, raw_url)?;
        if self.approved.check_url(action, parsed.as_str()).is_ok() {
            return Ok(parsed);
        }
        if let Some(cap) = &self.pregrant_cap {
            cap.check_url(action, parsed.as_str())?;
        }
        self.granted.check_url(action, parsed.as_str())?;
        Ok(parsed)
    }

    pub fn check_host(&self, action: &str, host: &str) -> NativeResult<()> {
        self.ceiling.check_host(action, host)?;
        if self.approved.check_host(action, host).is_ok() {
            return Ok(());
        }
        if let Some(cap) = &self.pregrant_cap {
            cap.check_host(action, host)?;
        }
        self.granted.check_host(action, host)
    }

    pub fn check_resource(&self, action: &str, resource: &str) -> NativeResult<()> {
        self.ceiling.check_resource(action, resource)?;
        if self.approved.check_resource(action, resource).is_ok() {
            return Ok(());
        }
        if let Some(cap) = &self.pregrant_cap {
            cap.check_resource(action, resource)?;
        }
        self.granted.check_resource(action, resource)
    }
}

#[derive(Debug, Clone, Copy)]
enum ScopeKind {
    Path,
    Url,
    Host,
    Resource,
}

fn compile_rule(rule: &PermissionRule, vars: &ScopeVars) -> NativeResult<CompiledRule> {
    let (effect, action, scope) = match rule {
        PermissionRule::AllowShort(a) => (Effect::Allow, a.trim(), None),
        PermissionRule::Allow { allow, scope } => (Effect::Allow, allow.trim(), scope.as_ref()),
        PermissionRule::Deny { deny, scope } => (Effect::Deny, deny.trim(), scope.as_ref()),
    };

    if action.is_empty() {
        return Err(NativeError::InvalidParam(
            "permission action must not be empty".into(),
        ));
    }

    let compiled_scope = match scope {
        None => None,
        Some(s) => Some(CompiledScope {
            paths: compile_globs(
                s.paths.iter().map(|p| vars.expand_pattern(p)),
                "scope.paths",
            )?,
            urls: compile_globs(s.urls.iter().cloned(), "scope.urls")?,
            hosts: compile_globs(s.hosts.iter().cloned(), "scope.hosts")?,
            resources: compile_globs(s.resources.iter().cloned(), "scope.resources")?,
            deny: compile_globs(
                s.deny.iter().map(|p| vars.expand_pattern(p)),
                "scope.deny",
            )?,
        }),
    };

    Ok(CompiledRule {
        effect,
        action: action.to_string(),
        scope: compiled_scope,
    })
}

fn compile_globs(
    patterns: impl Iterator<Item = String>,
    field: &str,
) -> NativeResult<Vec<GlobMatcher>> {
    let mut matchers = Vec::new();
    for pattern in patterns {
        let glob = Glob::new(&pattern).map_err(|e| {
            NativeError::InvalidParam(format!("invalid glob `{pattern}` in {field}: {e}"))
        })?;
        matchers.push(glob.compile_matcher());
    }
    Ok(matchers)
}

fn scope_matches(scope: &CompiledScope, target: &str, kind: ScopeKind) -> bool {
    let list = match kind {
        ScopeKind::Path => &scope.paths,
        ScopeKind::Url => &scope.urls,
        ScopeKind::Host => &scope.hosts,
        ScopeKind::Resource => &scope.resources,
    };
    if list.is_empty() {
        return false;
    }
    list.iter().any(|m| m.is_match(target))
}

/// Match dot-separated action patterns.
/// Supports `"root"`, `"*"`, exact match (`"fs.read"`), and prefix wildcard (`"net.*"`, `"net.http.*"`).
pub fn action_matches(pattern: &str, action: &str) -> bool {
    if pattern == "root" || pattern == "*" {
        return true;
    }
    if pattern == action {
        return true;
    }
    if let Some(prefix) = pattern.strip_suffix(".*") {
        return action
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.starts_with('.'));
    }
    false
}

/// Canonicalize an existing path or canonicalize its deepest existing ancestor and
/// lexically resolve remaining path components (blocking `..` traversal).
pub fn canonical_or_lexical(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };

    let mut existing = abs.clone();
    let mut tail = Vec::new();
    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail.push(name.to_os_string());
        } else {
            break;
        }
        if !existing.pop() {
            break;
        }
    }

    let mut base = std::fs::canonicalize(&existing).unwrap_or(existing);
    for seg in tail.into_iter().rev() {
        base.push(seg);
    }
    lexical_normalize(&base)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

pub fn normalize_for_glob(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn escape_glob_literal(literal: &str) -> String {
    let mut out = String::with_capacity(literal.len());
    for ch in literal.chars() {
        if matches!(ch, '*' | '?' | '[' | ']' | '{' | '}') {
            out.push('[');
            out.push(ch);
            out.push(']');
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_vars() -> ScopeVars {
        ScopeVars {
            app_data: PathBuf::from("/tmp/cg-test-appdata"),
            documents: Some(PathBuf::from("/tmp/cg-test-docs")),
            downloads: Some(PathBuf::from("/tmp/cg-test-downloads")),
            temp: PathBuf::from("/tmp"),
            home: Some(PathBuf::from("/tmp/cg-test-home")),
        }
    }

    #[test]
    fn wildcard_and_deny_precedence() {
        let rules: Vec<PermissionRule> = serde_json::from_str(
            r#"[
                "net.*",
                { "deny": "net.tcp.listen" }
            ]"#,
        )
        .unwrap();
        let policy = Policy::compile(rules, test_vars()).unwrap();

        assert!(policy.check_action("net.http.request").is_ok());
        assert!(policy.check_action("net.tcp.connect").is_ok());
        assert!(policy.check_action("net.tcp.listen").is_err());
        assert!(policy.check_action("fs.read").is_err());
    }

    #[test]
    fn root_respects_explicit_deny() {
        let rules: Vec<PermissionRule> = serde_json::from_str(
            r#"[
                "root",
                { "deny": "fs.remove" }
            ]"#,
        )
        .unwrap();
        let policy = Policy::compile(rules, test_vars()).unwrap();

        assert!(policy.check_action("net.tcp.connect").is_ok());
        assert!(policy.check_action("ext.sync.pause").is_ok());
        assert!(policy.check_action("fs.remove").is_err());
    }

    #[test]
    fn path_scope_blocks_traversal_and_secret_files() {
        let rules: Vec<PermissionRule> = serde_json::from_str(
            r#"[
                {
                    "allow": "fs.*",
                    "scope": {
                        "paths": ["$DOCUMENTS/**"],
                        "deny": ["**/.env", "**/.ssh/**"]
                    }
                }
            ]"#,
        )
        .unwrap();
        let policy = Policy::compile(rules, test_vars()).unwrap();

        assert!(
            policy
                .check_path("fs.read", Path::new("/tmp/cg-test-docs/notes/a.md"))
                .is_ok()
        );
        assert!(
            policy
                .check_path("fs.read", Path::new("/tmp/cg-test-docs/notes/.env"))
                .is_err()
        );
        assert!(
            policy
                .check_path(
                    "fs.read",
                    Path::new("/tmp/cg-test-docs/../../etc/passwd")
                )
                .is_err()
        );
    }

    #[test]
    fn effective_policy_enforces_host_ceiling_and_user_gesture() {
        let ceiling = Policy::compile(
            serde_json::from_str(r#"["fs.read", "net.http.*", "ext.sync.*"]"#).unwrap(),
            test_vars(),
        )
        .unwrap();
        let granted = Policy::compile(
            serde_json::from_str(
                r#"[
                    "root",
                    {
                        "allow": "ext.sync.bucket",
                        "scope": { "resources": ["tenant-a/*"] }
                    }
                ]"#,
            )
            .unwrap(),
            test_vars(),
        )
        .unwrap();

        let eff = EffectivePolicy::new(ceiling, granted);
        // Even with task-level root, host ceiling blocks net.tcp.connect.
        assert!(eff.check_action("net.tcp.connect").is_err());
        assert!(eff.check_action("net.http.request").is_ok());
        assert!(eff.check_resource("ext.sync.bucket", "tenant-a/photos").is_ok());

        // User gesture grants single file access even for a minimal task.
        let minimal_ceiling = Policy::compile(vec![], test_vars()).unwrap();
        let minimal_granted = Policy::compile(vec![], test_vars()).unwrap();
        let mut minimal = EffectivePolicy::new(minimal_ceiling, minimal_granted);
        minimal
            .grant_user_path(Path::new("/tmp/picked.txt"), true)
            .unwrap();
        assert!(
            minimal
                .check_path("fs.read", Path::new("/tmp/picked.txt"))
                .is_ok()
        );
        assert!(
            minimal
                .check_path("fs.read", Path::new("/tmp/other.txt"))
                .is_err()
        );

        // User-picked files with glob metacharacters (`[1]`) must match literally without glob errors.
        minimal
            .grant_user_path(Path::new("/tmp/report[1].pdf"), false)
            .unwrap();
        assert!(
            minimal
                .check_path("fs.read", Path::new("/tmp/report[1].pdf"))
                .is_ok()
        );
        assert!(
            minimal
                .check_path("fs.read", Path::new("/tmp/report1.pdf"))
                .is_err()
        );
    }
}
