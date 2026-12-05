use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use orca_runtime::history::{SessionSummary, SessionSummaryPage};
use orca_runtime::surface::RuntimeSurfaceHostHandle;

use crate::session_picker_actions::{SESSION_PICKER_PAGE_SIZE, session_catalog_identity};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum ProjectKey {
    Canonical(PathBuf),
    Saved(String),
}

pub(crate) struct CatalogProject<'a> {
    pub key: Cow<'a, ProjectKey>,
    pub label: &'a str,
    pub current: bool,
    pub sessions: Vec<&'a SessionSummary>,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionCatalog {
    workspace_path: String,
    query: Option<String>,
    archived: bool,
    page: SessionSummaryPage,
    loaded_pages: usize,
    seen: HashSet<String>,
    children: HashMap<String, Vec<usize>>,
    scheduled_children: HashMap<PathBuf, bool>,
    revision: u64,
    project_keys: HashMap<String, ProjectKey>,
}

impl SessionCatalog {
    pub(crate) fn empty(workspace_path: &str, archived: bool) -> Self {
        let mut catalog = Self {
            workspace_path: workspace_path.into(),
            query: None,
            loaded_pages: 0,
            archived,
            page: SessionSummaryPage {
                sessions: vec![],
                next_offset: None,
                backfill_complete: true,
            },
            seen: HashSet::new(),
            children: HashMap::new(),
            scheduled_children: HashMap::new(),
            revision: 0,
            project_keys: HashMap::new(),
        };
        cache_project_key(&mut catalog.project_keys, workspace_path);
        catalog
    }

    pub(crate) fn from_page(workspace_path: &str, mut page: SessionSummaryPage) -> Self {
        let mut catalog = Self::empty(workspace_path, false);
        let mut seen = HashSet::new();
        page.sessions.retain(|session| {
            !session.archived && seen.insert(session_catalog_identity(session).to_owned())
        });
        catalog.replace_page(page);
        catalog
    }

    pub(crate) fn reset(&mut self, archived: bool) {
        self.archived = archived;
        self.replace_page(SessionSummaryPage {
            sessions: vec![],
            next_offset: None,
            backfill_complete: true,
        });
    }

    pub(crate) fn reload(&mut self, query: Option<&str>, archived: bool) -> io::Result<()> {
        let page = read_page(0, query, archived)?;
        self.query = query.map(str::to_owned);
        self.archived = archived;
        self.replace_page(page);
        Ok(())
    }

    pub(crate) fn replace_page(&mut self, page: SessionSummaryPage) {
        self.seen.clear();
        for session in &page.sessions {
            self.seen
                .insert(session_catalog_identity(session).to_owned());
            cache_project_key(&mut self.project_keys, &session.cwd);
        }
        self.page = page;
        self.loaded_pages = 1;
        self.rebuild_child_index(SessionSummary::is_scheduled_run_for_catalog);
    }

    pub(crate) fn has_more(&self) -> bool {
        self.page.next_offset.is_some()
    }

    pub(crate) fn load_more(&mut self) -> io::Result<bool> {
        self.load_more_with(read_page)
    }

    pub(crate) fn load_more_with(
        &mut self,
        read: impl FnOnce(usize, Option<&str>, bool) -> io::Result<SessionSummaryPage>,
    ) -> io::Result<bool> {
        let Some(offset) = self.page.next_offset else {
            return Ok(false);
        };
        let page = read(offset, self.query.as_deref(), self.archived)?;
        for session in page.sessions {
            if session.archived == self.archived
                && self
                    .seen
                    .insert(session_catalog_identity(&session).to_owned())
            {
                cache_project_key(&mut self.project_keys, &session.cwd);
                self.page.sessions.push(session);
            }
        }
        self.page.next_offset = page.next_offset.filter(|next| *next > offset);
        self.page.backfill_complete = page.backfill_complete;
        self.loaded_pages += 1;
        self.rebuild_child_index(SessionSummary::is_scheduled_run_for_catalog);
        Ok(true)
    }

    pub(crate) fn loaded_pages(&self) -> usize {
        self.loaded_pages
    }

    pub(crate) fn sessions(&self) -> &[SessionSummary] {
        &self.page.sessions
    }

    pub(crate) fn is_scheduled_child(&self, session: &SessionSummary) -> bool {
        self.scheduled_children.get(&session.path) == Some(&true)
    }

    pub(crate) fn backfill_complete(&self) -> bool {
        self.page.backfill_complete
    }

    pub(crate) fn key(&self, cwd: &str) -> Cow<'_, ProjectKey> {
        self.project_keys.get(cwd).map_or_else(
            || Cow::Owned(ProjectKey::Saved(cwd.to_owned())),
            Cow::Borrowed,
        )
    }

    #[cfg(test)]
    pub(crate) fn is_current_project(&self, session: &SessionSummary) -> bool {
        self.is_project(session, &self.workspace_path)
    }

    pub(crate) fn is_project(&self, session: &SessionSummary, workspace_path: &str) -> bool {
        self.key(&session.cwd) == self.key(workspace_path)
    }

    pub(crate) fn insert_threads_summary(&mut self, summary: &SessionSummary) {
        if !self
            .sessions()
            .iter()
            .any(|session| session_catalog_identity(session) == session_catalog_identity(summary))
        {
            self.page.sessions.push(summary.clone());
            self.seen = self
                .page
                .sessions
                .iter()
                .map(|session| session_catalog_identity(session).to_owned())
                .collect();
            cache_project_key(&mut self.project_keys, &summary.cwd);
            self.rebuild_child_index(SessionSummary::is_scheduled_run_for_catalog);
        }
    }

    pub(crate) fn threads_projects<'a>(
        &'a self,
        opened: Option<&'a SessionSummary>,
        include: impl Fn(&SessionSummary) -> bool,
    ) -> Vec<CatalogProject<'a>> {
        let mut projects = self.projects_matching(&self.workspace_path, include);
        if let Some(opened) = opened.filter(|opened| {
            !opened.is_child_thread()
                && !self.sessions().iter().any(|session| {
                    session_catalog_identity(session) == session_catalog_identity(opened)
                })
        }) {
            let current = self.is_project(opened, &self.workspace_path);
            let key = self.key(&opened.cwd);
            let label = if current {
                &self.workspace_path
            } else {
                &opened.cwd
            };
            if let Some(project) = projects.iter_mut().find(|project| project.key == key) {
                project.sessions.push(opened);
                project
                    .sessions
                    .sort_by_key(|session| (Reverse(session.updated_at), &session.session_id));
            } else {
                projects.push(CatalogProject {
                    key,
                    label,
                    current,
                    sessions: vec![opened],
                });
            }
        }
        projects.sort_by(|left, right| {
            (
                !left.current,
                Reverse(left.sessions[0].updated_at),
                &left.key,
            )
                .cmp(&(
                    !right.current,
                    Reverse(right.sessions[0].updated_at),
                    &right.key,
                ))
        });
        projects
    }

    #[cfg(test)]
    pub(crate) fn projects(&self) -> Vec<CatalogProject<'_>> {
        self.projects_matching(&self.workspace_path, |_| true)
    }

    pub(crate) fn projects_matching<'a>(
        &'a self,
        workspace_path: &'a str,
        include: impl Fn(&SessionSummary) -> bool,
    ) -> Vec<CatalogProject<'a>> {
        let current_key = self.key(workspace_path);
        let mut groups = BTreeMap::<_, Vec<_>>::new();
        for session in self.sessions().iter().filter(|session| {
            session.archived == self.archived && !session.is_child_thread() && include(session)
        }) {
            groups
                .entry(self.key(&session.cwd))
                .or_default()
                .push(session);
        }
        let mut projects = Vec::new();
        for (key, mut sessions) in groups {
            sessions.sort_by_key(|session| (Reverse(session.updated_at), &session.session_id));
            let current = key == current_key;
            let label = if current {
                workspace_path
            } else {
                &sessions[0].cwd
            };
            projects.push(CatalogProject {
                key,
                label,
                current,
                sessions,
            });
        }
        projects.sort_by(|left, right| {
            (
                !left.current,
                Reverse(left.sessions[0].updated_at),
                &left.key,
            )
                .cmp(&(
                    !right.current,
                    Reverse(right.sessions[0].updated_at),
                    &right.key,
                ))
        });
        projects
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    fn rebuild_child_index(&mut self, classify: impl Fn(&SessionSummary) -> io::Result<bool>) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_REVISION: AtomicU64 = AtomicU64::new(1);
        self.revision = NEXT_REVISION.fetch_add(1, Ordering::Relaxed);
        self.children.clear();
        let sessions = &self.page.sessions;
        for (index, session) in sessions.iter().enumerate() {
            if session.archived == self.archived
                && session.is_child_thread()
                && let Some(parent) = &session.parent_id
            {
                let scheduled = self
                    .scheduled_children
                    .entry(session.path.clone())
                    .or_insert_with(|| classify(session).unwrap_or(false));
                if *scheduled {
                    continue;
                }
                self.children.entry(parent.clone()).or_default().push(index);
            }
        }
        for children in self.children.values_mut() {
            children.sort_by_key(|&index| {
                let session = &sessions[index];
                (Reverse(session.updated_at), &session.session_id)
            });
        }
    }

    pub(crate) fn children_of(&self, parent_id: &str) -> impl Iterator<Item = &SessionSummary> {
        self.children
            .get(parent_id)
            .into_iter()
            .flatten()
            .map(|&index| &self.page.sessions[index])
    }
}

fn cache_project_key(keys: &mut HashMap<String, ProjectKey>, cwd: &str) {
    keys.entry(cwd.to_owned())
        .or_insert_with(|| match Path::new(cwd).canonicalize() {
            Ok(path) => ProjectKey::Canonical(path),
            Err(_) => ProjectKey::Saved(cwd.to_owned()),
        });
}

pub(crate) fn read_page(
    offset: usize,
    query: Option<&str>,
    archived: bool,
) -> std::io::Result<SessionSummaryPage> {
    #[cfg(test)]
    if let Some(page) =
        TEST_PAGES.with_borrow_mut(|pages| pages.as_mut().and_then(|pages| pages.pop_front()))
    {
        assert_eq!(page.0, offset);
        return page.1;
    }
    if archived {
        RuntimeSurfaceHostHandle::list_saved_session_page_with_archived(
            offset,
            SESSION_PICKER_PAGE_SIZE,
            query,
        )
    } else {
        RuntimeSurfaceHostHandle::list_saved_session_page(offset, SESSION_PICKER_PAGE_SIZE, query)
    }
}

#[cfg(test)]
type TestPages = std::collections::VecDeque<(usize, io::Result<SessionSummaryPage>)>;

#[cfg(test)]
thread_local! {
    static TEST_PAGES: std::cell::RefCell<Option<TestPages>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_pages(
    pages: impl IntoIterator<Item = (usize, SessionSummaryPage)>,
    run: impl FnOnce(),
) {
    with_page_results(
        pages.into_iter().map(|(offset, page)| (offset, Ok(page))),
        run,
    );
}

#[cfg(test)]
fn with_page_results(
    pages: impl IntoIterator<Item = (usize, io::Result<SessionSummaryPage>)>,
    run: impl FnOnce(),
) {
    struct ClearPages;
    impl Drop for ClearPages {
        fn drop(&mut self) {
            TEST_PAGES.with_borrow_mut(|pages| *pages = None);
        }
    }
    TEST_PAGES.with_borrow_mut(|current| *current = Some(pages.into_iter().collect()));
    let _clear = ClearPages;
    run();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(id: &str, cwd: &str) -> SessionSummary {
        serde_json::from_value(serde_json::json!({
            "session_id": id, "storage_identity": id, "title": id, "cwd": cwd,
            "provider": "deepseek", "created_at": "2026-11-29T00:00:00Z",
            "updated_at": "2026-11-29T00:00:00Z", "path": format!("{id}.jsonl"),
            "archived": false, "forked": false, "runtime_workspace_roots": [],
            "permission_rule_count": 0, "additional_working_directories": [],
            "network_domain_permissions": {},
        }))
        .unwrap()
    }

    fn catalog(sessions: Vec<SessionSummary>) -> SessionCatalog {
        SessionCatalog::from_page(
            "/work/current",
            SessionSummaryPage {
                sessions,
                next_offset: None,
                backfill_complete: true,
            },
        )
    }

    const RUN_MARKER: &str = concat!(
        r#"{"type":"runtime.scheduled_run.marker","ignorable":true,"version":1,"owner_session":"parent","task_id":"s1","run_id":"r1","due_at_ms":0}"#,
        "\n"
    );

    #[test]
    fn child_catalog_stops_at_the_first_turn_record() {
        let home = tempfile::tempdir().unwrap();
        let mut child = summary("ordinary", "/work/current");
        child.parent_id = Some("parent".into());
        child.path = home.path().join("ordinary.jsonl");
        let message = "{\"type\":\"conversation.message\",\"message\":{\"role\":\"user\",\"content\":\"work\"}}\n";
        std::fs::write(
            &child.path,
            format!("{}{RUN_MARKER}", message.repeat(10_000)),
        )
        .unwrap();
        assert!(child.is_scheduled_run().unwrap());
        assert_eq!(catalog(vec![child]).children_of("parent").count(), 1);
    }

    #[test]
    fn child_catalog_keeps_classifications_when_pages_change() {
        let home = tempfile::tempdir().unwrap();
        let child = |id: &str| {
            let mut session = summary(id, "/work/current");
            session.parent_id = Some("parent".into());
            session.path = home.path().join(format!("{id}.jsonl"));
            session
        };
        let ordinary = child("ordinary");
        let scheduled = child("scheduled");
        let additional = child("additional");
        std::fs::write(&ordinary.path, "").unwrap();
        std::fs::write(&scheduled.path, RUN_MARKER).unwrap();
        std::fs::write(&additional.path, RUN_MARKER).unwrap();
        let page = SessionSummaryPage {
            sessions: vec![ordinary.clone(), scheduled.clone()],
            next_offset: Some(2),
            backfill_complete: true,
        };
        let mut catalog = SessionCatalog::from_page("/work/current", page.clone());
        let visible = |catalog: &SessionCatalog| {
            catalog
                .children_of("parent")
                .map(|row| row.session_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(visible(&catalog), ["ordinary"]);
        catalog.rebuild_child_index(|_| panic!("read a cached conversation again"));
        assert_eq!(visible(&catalog), ["ordinary"]);
        // Make a second read of either path observable in the list.
        std::fs::write(&ordinary.path, RUN_MARKER).unwrap();
        std::fs::remove_file(&scheduled.path).unwrap();
        catalog.replace_page(page);
        assert_eq!(visible(&catalog), ["ordinary"]);
        assert!(
            catalog
                .load_more_with(|_, _, _| Ok(SessionSummaryPage {
                    sessions: vec![additional],
                    next_offset: None,
                    backfill_complete: true,
                }))
                .unwrap()
        );
        assert_eq!(visible(&catalog), ["ordinary"]);
    }

    #[test]
    fn failed_reload_keeps_loading_the_previous_sessions_query() {
        let mut first = summary("first", "/work/current");
        first.archived = true;
        let mut second = summary("second", "/work/current");
        second.archived = true;
        let mut catalog = SessionCatalog::empty("/work/current", false);

        with_page_results(
            [
                (
                    0,
                    Ok(SessionSummaryPage {
                        sessions: vec![first],
                        next_offset: Some(1),
                        backfill_complete: true,
                    }),
                ),
                (0, Err(io::Error::other("saved conversations unavailable"))),
            ],
            || {
                catalog.reload(Some("previous"), true).unwrap();
                assert!(catalog.reload(Some("different"), false).is_err());
            },
        );

        assert!(
            catalog
                .load_more_with(|offset, query, archived| {
                    assert_eq!((offset, query, archived), (1, Some("previous"), true));
                    Ok(SessionSummaryPage {
                        sessions: vec![second],
                        next_offset: None,
                        backfill_complete: true,
                    })
                })
                .unwrap()
        );
        assert_eq!(
            catalog
                .sessions()
                .iter()
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            ["first", "second"]
        );
    }

    #[test]
    fn catalog_keeps_distinct_histories_with_the_same_session_id() {
        let mut original = summary("original-record", "/work/current");
        original.session_id = "shared-parent".into();
        let mut copied = summary("copied-record", "/work/current");
        copied.session_id = original.session_id.clone();
        let mut later = summary("later-record", "/work/current");
        later.session_id = original.session_id.clone();
        let mut child = summary("child", "/work/current");
        child.parent_id = Some(original.session_id.clone());

        let mut catalog = SessionCatalog::from_page(
            "/work/current",
            SessionSummaryPage {
                sessions: vec![original.clone(), original, copied.clone(), child],
                next_offset: Some(3),
                backfill_complete: true,
            },
        );
        assert!(
            catalog
                .load_more_with(|_, _, _| {
                    Ok(SessionSummaryPage {
                        sessions: vec![copied, later],
                        next_offset: None,
                        backfill_complete: true,
                    })
                })
                .unwrap()
        );

        assert_eq!(
            catalog.projects()[0]
                .sessions
                .iter()
                .map(|session| session.storage_identity.as_str())
                .collect::<Vec<_>>(),
            ["original-record", "copied-record", "later-record"]
        );
        assert_eq!(
            catalog
                .children_of("shared-parent")
                .map(|session| session.storage_identity.as_str())
                .collect::<Vec<_>>(),
            ["child"]
        );
    }

    #[test]
    fn catalog_groups_children_under_their_parent() {
        let parent = summary("parent", "/work/current");
        let mut child = summary("child", "/work/current");
        child.parent_id = Some("parent".into());
        let mut newest = summary("newest", "/work/current");
        newest.parent_id = Some("parent".into());
        newest.updated_at += chrono::TimeDelta::hours(1);
        let mut fork = summary("fork", "/work/current");
        fork.parent_id = Some("parent".into());
        fork.forked = true;
        let catalog = catalog(vec![parent, child, fork, newest]);
        assert_eq!(catalog.projects()[0].sessions.len(), 2);
        assert_eq!(
            catalog
                .children_of("parent")
                .map(|session| session.session_id.as_str())
                .collect::<Vec<_>>(),
            ["newest", "child"]
        );
    }

    #[test]
    fn catalog_lookup_falls_back_to_the_string_for_an_uncached_cwd() {
        let mut catalog = catalog(vec![summary("saved", "/work/current")]);
        catalog.project_keys.clear();
        assert!(catalog.is_current_project(&catalog.sessions()[0]));
        assert_eq!(
            catalog.projects()[0].key.as_ref(),
            &ProjectKey::Saved("/work/current".into())
        );
    }
}
