use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use globset::{Glob, GlobMatcher};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{NativeError, NativeResult};
use crate::permission::normalize_for_glob;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchOptions {
    pub path: PathBuf,
    #[serde(default = "default_true")]
    pub recursive: bool,
    /// Debounce window in milliseconds per path + kind to coalesce noisy OS events.
    #[serde(default = "default_debounce_ms")]
    pub debounce_ms: u64,
    /// Optional glob patterns to ignore (e.g. `**/.git/**`, `**/*.tmp`).
    #[serde(default)]
    pub ignore: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchEventPayload {
    pub handle_id: String,
    pub kind: String,
    pub paths: Vec<String>,
    pub timestamp_ms: i64,
}

fn default_true() -> bool {
    true
}

fn default_debounce_ms() -> u64 {
    120
}

struct ActiveWatch {
    _watcher: RecommendedWatcher,
}

/// Manages active filesystem watchers keyed by `handle_id`.
/// Can be used directly by custom Rust background services or bridged to WebView `.cga` tasks.
#[derive(Clone, Default)]
pub struct WatchManager {
    watchers: Arc<Mutex<HashMap<String, ActiveWatch>>>,
}

impl WatchManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn watch<F>(&self, options: WatchOptions, on_event: F) -> NativeResult<String>
    where
        F: Fn(WatchEventPayload) + Send + Sync + 'static,
    {
        if !options.path.exists() {
            return Err(NativeError::NotFound(format!(
                "watch path does not exist: {}",
                options.path.display()
            )));
        }

        let mut ignore_matchers: Vec<GlobMatcher> = Vec::with_capacity(options.ignore.len());
        for pat in &options.ignore {
            let glob = Glob::new(pat)
                .map_err(|e| NativeError::InvalidParam(format!("invalid ignore glob `{pat}`: {e}")))?;
            ignore_matchers.push(glob.compile_matcher());
        }

        let handle_id = format!("watch_{}", Uuid::new_v4().simple());
        let cb_handle_id = handle_id.clone();
        let debounce = Duration::from_millis(options.debounce_ms);
        let last_seen: Arc<Mutex<HashMap<String, Instant>>> = Arc::new(Mutex::new(HashMap::new()));

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            let Ok(event) = res else {
                return;
            };
            let kind = classify_kind(&event.kind);
            if kind == "other" {
                return;
            }

            let filtered: Vec<String> = event
                .paths
                .iter()
                .map(|p| normalize_for_glob(p))
                .filter(|p| !ignore_matchers.iter().any(|m| m.is_match(p)))
                .collect();

            if filtered.is_empty() {
                return;
            }

            if !debounce.is_zero() {
                let key = format!("{kind}:{}", filtered.join("|"));
                let now = Instant::now();
                let mut seen = last_seen.lock().unwrap();
                if let Some(prev) = seen.get(&key)
                    && now.duration_since(*prev) < debounce
                {
                    return;
                }
                if seen.len() >= 1024 {
                    seen.retain(|_, ts| now.duration_since(*ts) < debounce);
                }
                seen.insert(key, now);
            }

            let timestamp_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);

            on_event(WatchEventPayload {
                handle_id: cb_handle_id.clone(),
                kind: kind.to_string(),
                paths: filtered,
                timestamp_ms,
            });
        })
        .map_err(|e| NativeError::Internal(format!("failed to create watcher: {e}")))?;

        let mode = if options.recursive {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        watcher
            .watch(&options.path, mode)
            .map_err(|e| NativeError::Internal(format!("failed to watch path: {e}")))?;

        self.watchers
            .lock()
            .unwrap()
            .insert(handle_id.clone(), ActiveWatch { _watcher: watcher });
        Ok(handle_id)
    }

    pub fn unwatch(&self, handle_id: &str) -> bool {
        self.watchers.lock().unwrap().remove(handle_id).is_some()
    }

    pub fn active_count(&self) -> usize {
        self.watchers.lock().unwrap().len()
    }
}

fn classify_kind(kind: &EventKind) -> &'static str {
    match kind {
        EventKind::Create(_) => "create",
        EventKind::Modify(_) => "modify",
        EventKind::Remove(_) => "remove",
        _ => "other",
    }
}
