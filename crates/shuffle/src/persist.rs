//! Writes the per-user state file whenever Quota state or tool lists change,
//! debounced so a burst of changes is one write.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use shuffle_core::catalog::{Catalog, ToolSource};
use shuffle_core::dispatch::{Clock, Dispatcher, ToolOffers, Transport};
use shuffle_core::state::{self, StateDoc};

pub const DEBOUNCE: Duration = Duration::from_secs(1);

/// Loads the state file for startup. Problems are logged and yield an empty
/// document: losing Quota state is safe (ADR-0002).
pub fn load_or_empty(path: &std::path::Path) -> StateDoc {
    match state::load(path) {
        Ok(doc) => doc,
        Err(e) => {
            tracing::warn!(error = %e, "ignoring state file; starting with empty state");
            StateDoc::default()
        }
    }
}

/// Runs until the task is dropped. Call [`save_now`] on shutdown for the last
/// changes.
pub async fn run<T, O, C, S>(
    path: PathBuf,
    dispatcher: Arc<Dispatcher<T, O, C>>,
    catalog: Arc<Catalog<S>>,
    mut previous: StateDoc,
) where
    T: Transport,
    O: ToolOffers,
    C: Clock,
    S: ToolSource,
{
    let mut quota = dispatcher.quota_changes();
    let mut tools = catalog.subscribe();
    loop {
        tokio::select! {
            r = quota.changed() => if r.is_err() { return },
            r = tools.changed() => if r.is_err() { return },
        }
        tokio::time::sleep(DEBOUNCE).await;
        quota.borrow_and_update();
        tools.borrow_and_update();
        previous = save_now(&path, &dispatcher, &catalog, &previous);
    }
}

/// Saves the current state merged with the file; returns what was written, or
/// `previous` if the write failed (the failure is logged).
pub fn save_now<T, O, C, S>(
    path: &std::path::Path,
    dispatcher: &Dispatcher<T, O, C>,
    catalog: &Catalog<S>,
    previous: &StateDoc,
) -> StateDoc
where
    T: Transport,
    O: ToolOffers,
    C: Clock,
    S: ToolSource,
{
    let now = Timestamp::now();
    let mine = StateDoc::from_live(dispatcher.export_quota(), catalog.snapshot(), previous, now);
    match state::save_merged(path, mine, now) {
        Ok(written) => written,
        Err(e) => {
            tracing::warn!(error = %e, "cannot write state file");
            previous.clone()
        }
    }
}
