use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use super::threads::{ThreadRow, ThreadsState, thread_rows};
#[cfg(test)]
use orca_runtime::history::SessionSummaryPage;

use crate::protocol::TuiEvent;
use crate::session_catalog::SessionCatalog;
use crate::types::AppState;

const LOAD_FAILED: &str = "Could not load saved conversations.";

static NEXT_CATALOG_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
pub(crate) struct CatalogLoading {
    requested_query: Option<String>,
    loaded_query: Option<String>,
    pending: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatalogMode {
    Browse,
    Search,
}

#[doc(hidden)]
#[derive(Clone, Debug)]
pub struct CatalogCompletion {
    token: u64,
    mode: CatalogMode,
    query: String,
    final_read: bool,
    result: Result<SessionCatalog, String>,
}

fn failure_notice() -> String {
    let (key, verb) = super::threads::SHORTCUTS[0];
    format!("{LOAD_FAILED} Ctrl+{} to {verb}.", key.to_ascii_uppercase())
}

pub(crate) fn search_pending(state: &AppState, threads: &ThreadsState) -> bool {
    let loading = threads
        .search
        .as_ref()
        .map_or(&threads.loading, |search| &search.loading);
    state.catalog_read.is_some()
        && (loading.loaded_query.as_ref() != Some(&threads.query) || loading.pending.is_some())
}

pub(crate) fn refresh(state: &mut AppState) {
    if let Some(console) = state.console.as_mut() {
        console.threads.loading.requested_query = None;
        if let Some(search) = &mut console.threads.search {
            search.loading.requested_query = None;
        }
        request(state, false);
    }
}

pub(crate) fn request(state: &mut AppState, more: bool) {
    let Some(console) = state.console.as_mut() else {
        return;
    };
    let Some(event_tx) = state.console_event_tx.clone() else {
        return;
    };
    let threads = &mut console.threads;
    if state.catalog_read.is_some() {
        return;
    }
    let (mode, loading, catalog) = match &mut threads.search {
        Some(search) => (CatalogMode::Search, &mut search.loading, &search.catalog),
        None => (CatalogMode::Browse, &mut threads.loading, &threads.catalog),
    };
    let same_query = loading.requested_query.as_ref() == Some(&threads.query);
    if !more && same_query {
        return;
    }
    let loaded_query_matches = loading.loaded_query.as_ref() == Some(&threads.query);
    let page = if more && same_query && loaded_query_matches {
        let Some(catalog) = catalog.as_ref().filter(|catalog| catalog.has_more()) else {
            return;
        };
        Some(catalog.clone())
    } else {
        None
    };
    let pages_to_refresh = if loaded_query_matches {
        catalog.as_ref().map_or(1, SessionCatalog::loaded_pages)
    } else {
        1
    };
    #[cfg(test)]
    let Some(loader) = TEST_LOADER.with_borrow(Clone::clone) else {
        return;
    };
    #[cfg(not(test))]
    let loader = |_: &str, offset: usize, query: Option<&str>| {
        orca_runtime::surface::RuntimeSurfaceHostHandle::list_saved_session_page_with_parent_context(
            offset,
            crate::session_picker_actions::SESSION_PICKER_PAGE_SIZE,
            query,
        )
    };
    let workspace = state.workspace_path.clone();
    let query = threads.query.clone();
    let token = NEXT_CATALOG_ID.fetch_add(1, Ordering::Relaxed);
    match std::thread::Builder::new()
        .name("orca-tui-threads-catalog".into())
        .spawn(move || {
            let filter = (!query.is_empty()).then_some(query.as_str());
            let send = |result: io::Result<SessionCatalog>, final_read| {
                event_tx
                    .send(TuiEvent::ThreadsCatalogLoaded(Box::new(
                        CatalogCompletion {
                            token,
                            mode,
                            query: query.clone(),
                            final_read,
                            result: result.map_err(|error| error.to_string()),
                        },
                    )))
                    .is_ok()
            };
            let read_first = || {
                let mut catalog =
                    SessionCatalog::from_page(&workspace, loader(&workspace, 0, filter)?);
                if catalog.backfill_complete() {
                    for _ in 1..pages_to_refresh {
                        if !catalog
                            .load_more_with(|offset, _, _| loader(&workspace, offset, filter))?
                        {
                            break;
                        }
                    }
                }
                Ok(catalog)
            };
            let result = if let Some(mut catalog) = page {
                catalog
                    .load_more_with(|offset, _, _| loader(&workspace, offset, filter))
                    .map(|_| catalog)
            } else {
                read_first()
            };
            let provisional = result
                .as_ref()
                .is_ok_and(|catalog| !catalog.backfill_complete());
            if send(result, !provisional) && provisional {
                #[cfg(not(test))]
                let result =
                    orca_runtime::surface::RuntimeSurfaceHostHandle::wait_for_saved_session_index()
                        .and_then(|()| read_first());
                #[cfg(test)]
                let result = read_first();
                let _ = send(result, true);
            }
        }) {
        Ok(_) => {
            loading.requested_query = Some(threads.query.clone());
            loading.pending = Some(token);
            state.catalog_read = Some(token);
        }
        Err(_) => threads.notice = Some(failure_notice()),
    }
}

pub(crate) fn apply(state: &mut AppState, completion: CatalogCompletion) {
    if state.catalog_read != Some(completion.token) {
        return;
    }
    if completion.final_read {
        state.catalog_read = None;
    }
    let Some(mut console) = state.console.take() else {
        return;
    };
    let threads = &mut console.threads;
    apply_to_threads(state, threads, completion);
    state.console = Some(console);
    if state.catalog_read.is_none() {
        request(state, false);
    }
}

fn apply_to_threads(state: &AppState, threads: &mut ThreadsState, completion: CatalogCompletion) {
    let active = match &threads.search {
        Some(_) => CatalogMode::Search,
        None => CatalogMode::Browse,
    };
    let (loading, catalog) = match completion.mode {
        CatalogMode::Browse => (&mut threads.loading, &mut threads.catalog),
        CatalogMode::Search => {
            let Some(search) = &mut threads.search else {
                return;
            };
            (&mut search.loading, &mut search.catalog)
        }
    };
    if loading.pending != Some(completion.token) {
        return;
    }
    if completion.final_read {
        loading.pending = None;
        if active != completion.mode {
            loading.requested_query = None;
        }
    }
    if active != completion.mode
        || threads.query != completion.query
        || loading.requested_query.as_ref() != Some(&completion.query)
    {
        return;
    }
    let Ok(loaded) = completion.result else {
        threads.notice = Some(failure_notice());
        return;
    };
    *catalog = Some(loaded);
    loading.loaded_query = Some(completion.query);
    threads.notice = None;
    if completion.final_read
        && active == CatalogMode::Search
        && !threads.query.is_empty()
        && !threads.selection_moved
    {
        let rows = thread_rows(state, threads);
        if let Some((index, row)) = rows
            .iter()
            .enumerate()
            .find(|(_, row)| matches!(row, ThreadRow::Session { .. } | ThreadRow::Current { .. }))
        {
            threads.selected = index;
            threads.selected_id = Some(row.identity());
            threads.scroll = 0;
            threads.reveal_selection = true;
        }
    }
}

#[cfg(test)]
type TestLoader = std::sync::Arc<
    dyn Fn(&str, usize, Option<&str>) -> io::Result<SessionSummaryPage> + Send + Sync,
>;

#[cfg(test)]
thread_local! {
    static TEST_LOADER: std::cell::RefCell<Option<TestLoader>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_catalog_loader(
    loader: impl Fn(&str, usize, Option<&str>) -> io::Result<SessionSummaryPage> + Send + Sync + 'static,
    run: impl FnOnce(),
) {
    struct ClearLoader;
    impl Drop for ClearLoader {
        fn drop(&mut self) {
            TEST_LOADER.with_borrow_mut(|loader| *loader = None);
        }
    }
    TEST_LOADER.with_borrow_mut(|current| *current = Some(std::sync::Arc::new(loader)));
    let _clear = ClearLoader;
    run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam_channel::unbounded;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    #[test]
    fn loading_more_retries_the_first_page_of_a_failed_search() {
        let (events, results) = unbounded();
        let mut state = AppState::new(unbounded().0, "test".into(), "model".into(), "/work".into());
        state.console = Some(Default::default());
        state.console_event_tx = Some(events);
        let first_broader_read = AtomicBool::new(true);

        with_catalog_loader(
            move |workspace, offset, query| {
                let (title, next_offset) = match (query, offset) {
                    (Some("build"), 0) => ("Build service", Some(1)),
                    (Some("buil"), 0) if first_broader_read.swap(false, Ordering::Relaxed) => {
                        return Err(io::Error::other("temporary read failure"));
                    }
                    (Some("buil"), 0) => ("Rebuilding cache", Some(1)),
                    (Some("buil"), 1) => ("Build docs", None),
                    _ => return Err(io::Error::other("unexpected page")),
                };
                Ok(SessionSummaryPage {
                    sessions: vec![
                        serde_json::from_value(serde_json::json!({
                            "session_id": title, "title": title, "cwd": workspace,
                            "provider": "test", "created_at": "2026-11-29T00:00:00Z",
                            "updated_at": "2026-11-29T00:00:00Z", "path": format!("{title}.jsonl"),
                            "archived": false, "forked": false, "runtime_workspace_roots": [],
                            "permission_rule_count": 0, "additional_working_directories": [],
                            "network_domain_permissions": {},
                        }))
                        .unwrap(),
                    ],
                    next_offset,
                    backfill_complete: true,
                })
            },
            || {
                let timeout = Duration::from_secs(2);
                super::super::actions::set_threads_query(&mut state, "build".into());
                state.update(results.recv_timeout(timeout).unwrap());
                super::super::actions::set_threads_query(&mut state, "buil".into());
                state.update(results.recv_timeout(timeout).unwrap());
                assert!(state.console.as_ref().unwrap().threads.notice.is_some());

                request(&mut state, true);
                state.update(results.recv_timeout(timeout).unwrap());
                let threads = &state.console.as_ref().unwrap().threads;
                let catalog = threads.visible_catalog().unwrap();
                let titles: Vec<_> = catalog
                    .sessions()
                    .iter()
                    .map(|session| session.title.as_str())
                    .collect();
                assert_eq!(titles, ["Rebuilding cache"]);
                assert!(threads.notice.is_none());
            },
        );
    }
}
