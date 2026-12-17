use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Context;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc::error::TrySendError;
use tokio::task::JoinHandle;

use crate::config::expand_tilde;

const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(200);

/// Watches configured skill directories for `.md` file changes and emits debounced notifications.
pub struct SkillWatcher {
    _watcher: RecommendedWatcher,
    task: JoinHandle<()>,
    watched_paths: Vec<PathBuf>,
}

impl Drop for SkillWatcher {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SkillWatcher {
    /// Starts watching `paths` with the default 200ms debounce window, sending `()` to `tx`
    /// whenever one or more `.md` files are created, modified, or removed.
    pub fn watch_default(
        paths: &[PathBuf],
        tx: tokio::sync::mpsc::Sender<()>,
    ) -> anyhow::Result<Self> {
        Self::watch(paths, tx, DEFAULT_DEBOUNCE)
    }

    /// Starts watching `paths` for `.md` file create/modify/remove events and sends a debounced
    /// `()` notification on `tx` after `debounce` of quiet time.
    pub fn watch(
        paths: &[PathBuf],
        tx: tokio::sync::mpsc::Sender<()>,
        debounce: Duration,
    ) -> anyhow::Result<Self> {
        let (raw_tx, mut raw_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

        let mut watcher =
            notify::recommended_watcher(move |res: notify::Result<Event>| match res {
                Ok(event) if is_relevant_event(&event) => {
                    let _ = raw_tx.send(());
                }
                Ok(_) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "skill directory watcher error");
                }
            })
            .context("failed to initialize filesystem watcher")?;

        let mut watched_paths = Vec::new();
        let mut seen = HashSet::new();

        for raw_path in paths {
            let resolved = match raw_path.to_str() {
                Some(s) if s.starts_with('~') => expand_tilde(s),
                _ => raw_path.clone(),
            };
            if !resolved.exists() || !seen.insert(resolved.clone()) {
                continue;
            }
            let mode = if resolved.is_dir() {
                RecursiveMode::Recursive
            } else {
                RecursiveMode::NonRecursive
            };
            watcher
                .watch(&resolved, mode)
                .with_context(|| format!("failed to watch skill path {}", resolved.display()))?;
            watched_paths.push(resolved);
        }

        let task = tokio::spawn(async move {
            while raw_rx.recv().await.is_some() {
                if !debounce.is_zero() {
                    let mut deadline = tokio::time::Instant::now() + debounce;
                    loop {
                        tokio::select! {
                            maybe = raw_rx.recv() => {
                                match maybe {
                                    Some(()) => {
                                        deadline = tokio::time::Instant::now() + debounce;
                                    }
                                    None => return,
                                }
                            }
                            _ = tokio::time::sleep_until(deadline) => {
                                break;
                            }
                        }
                    }
                }

                match tx.try_send(()) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Closed(_)) => break,
                }
            }
        });

        Ok(Self {
            _watcher: watcher,
            task,
            watched_paths,
        })
    }

    /// Starts watching `paths` and invokes `on_change` (debounced) whenever `.md` files change.
    pub fn watch_with_callback<F>(
        paths: &[PathBuf],
        debounce: Duration,
        mut on_change: F,
    ) -> anyhow::Result<Self>
    where
        F: FnMut() + Send + 'static,
    {
        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(4);
        let mut inner = Self::watch(paths, tx, debounce)?;
        let watcher_task = std::mem::replace(&mut inner.task, tokio::spawn(async {}));
        inner.task = tokio::spawn(async move {
            let _inner_guard = AbortOnDrop(watcher_task);
            while rx.recv().await.is_some() {
                on_change();
            }
        });
        Ok(inner)
    }

    /// Returns the resolved paths actively registered with the filesystem watcher.
    pub fn watched_paths(&self) -> &[PathBuf] {
        &self.watched_paths
    }
}

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn is_relevant_event(event: &Event) -> bool {
    let is_change_kind = matches!(
        event.kind,
        EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
    );
    if !is_change_kind {
        return false;
    }
    event.paths.iter().any(|path| is_markdown_path(path))
}

fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn relevant_event_filters_to_markdown_changes() {
        let md_create = Event {
            kind: EventKind::Create(notify::event::CreateKind::File),
            paths: vec![PathBuf::from("/skills/rust.md")],
            attrs: Default::default(),
        };
        assert!(is_relevant_event(&md_create));

        let txt_modify = Event {
            kind: EventKind::Modify(notify::event::ModifyKind::Data(
                notify::event::DataChange::Content,
            )),
            paths: vec![PathBuf::from("/skills/notes.txt")],
            attrs: Default::default(),
        };
        assert!(!is_relevant_event(&txt_modify));

        let md_access = Event {
            kind: EventKind::Access(notify::event::AccessKind::Read),
            paths: vec![PathBuf::from("/skills/rust.md")],
            attrs: Default::default(),
        };
        assert!(!is_relevant_event(&md_access));

        let md_remove = Event {
            kind: EventKind::Remove(notify::event::RemoveKind::File),
            paths: vec![PathBuf::from("/skills/old/SKILL.MD")],
            attrs: Default::default(),
        };
        assert!(is_relevant_event(&md_remove));
    }

    #[tokio::test]
    async fn watcher_emits_debounced_notifications_for_md_changes_and_ignores_non_md() {
        let dir = tempfile::tempdir().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);

        let watcher =
            SkillWatcher::watch(&[dir.path().to_path_buf()], tx, Duration::from_millis(80))
                .unwrap();
        assert_eq!(watcher.watched_paths(), &[dir.path().to_path_buf()]);

        // Give OS watcher a brief moment to register inotify watches.
        tokio::time::sleep(Duration::from_millis(50)).await;

        // Non-markdown file should not trigger a notification.
        std::fs::write(dir.path().join("notes.txt"), "ignore me").unwrap();
        let non_md_res = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await;
        assert!(
            non_md_res.is_err(),
            "non-md file change should not trigger watcher"
        );

        // Rapid burst of .md writes should coalesce into a single debounced notification.
        let skill_path = dir.path().join("alpha.md");
        std::fs::write(&skill_path, "# v1\n").unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        std::fs::write(&skill_path, "# v2\n").unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        std::fs::write(dir.path().join("beta.md"), "# beta\n").unwrap();

        let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for debounced .md notification");
        assert!(first.is_some(), "watcher channel closed");

        // No duplicate burst notification immediately after.
        let extra = tokio::time::timeout(Duration::from_millis(180), rx.recv()).await;
        assert!(extra.is_err(), "burst should coalesce into one signal");

        // Removing a .md file also triggers a notification.
        std::fs::remove_file(&skill_path).unwrap();
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timed out waiting for .md removal notification")
            .expect("watcher channel closed");
    }

    #[tokio::test]
    async fn watcher_with_callback_invokes_closure_on_md_create() {
        let dir = tempfile::tempdir().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);

        let _watcher = SkillWatcher::watch_with_callback(
            &[dir.path().to_path_buf()],
            Duration::from_millis(50),
            move || {
                hits_clone.fetch_add(1, Ordering::SeqCst);
            },
        )
        .unwrap();

        tokio::time::sleep(Duration::from_millis(50)).await;
        std::fs::write(dir.path().join("skill.md"), "# Skill\n").unwrap();

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while hits.load(Ordering::SeqCst) == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(hits.load(Ordering::SeqCst) >= 1);
    }
}
