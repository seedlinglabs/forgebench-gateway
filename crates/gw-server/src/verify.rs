//! What `check` can't find without the server: settings and files that `serve` would refuse.

use crate::build::{open_client, open_pools, replay_entries, unserved};
use crate::caches::Caches;
use crate::managed;
use gw_policy_config::{BudgetLocation, Config, FeedListen, ReplayConfig};
use gw_types::{Clock, SystemClock};
use std::sync::Arc;

/// Every problem that would stop `serve`, apart from the stores that `check` opens itself. Nothing
/// is changed: a storage key is compared with the proof in the ledger, and a ledger without one is
/// fine. `note` gets what this build doesn't serve.
pub fn verify(config: &Config, note: &mut dyn FnMut(&str)) -> Vec<String> {
    let mut problems = Vec::new();
    let mut add = |result: Result<(), String>| problems.extend(result.err());
    add(open_client(config, 1, gw_http_client::LostEvents::default())
        .map(drop)
        .map_err(|error| error.0));
    if let Some(FeedListen::Tcp(_, Some((cert, key)))) =
        config.auth.feed.as_ref().map(|feed| &feed.listen)
    {
        let found = gw_http_server::tls::load(cert, Some(key)).map(drop);
        add(found.map_err(|_| crate::feed::UNCERTIFIED.to_owned()));
    }
    if let Some(directory) = &config.process.tokenizer_dir {
        add(gw_size::TokenCounter::load(directory).map(drop).map_err(|error| error.to_string()));
    }
    let clock: Arc<dyn Clock> = Arc::new(SystemClock::new());
    add(open_pools(config, &clock).map(drop).map_err(|error| error.0));
    add(Caches::new(&config.caches).map(drop).map_err(|error| error.0));
    if let Some(ReplayConfig::Valkey { max_entries, .. }) = &config.limits.replay {
        add(replay_entries(*max_entries).map(drop).map_err(|error| error.0));
    }
    if let Some(BudgetLocation::Sqlite { path, ledger_id: Some(id) }) =
        config.budget.as_ref().map(|budget| &budget.store)
    {
        if let Some(stored) = &config.managed.stored {
            let found = gw_stored_responses::StoredResponses::check(path, id, &stored.key);
            add(found.map_err(|_| managed::foreign("FORGEBENCH_STORED_RESPONSES_KEY")));
        }
        if let Some(batches) = &config.managed.batches {
            let found = gw_batches::BatchStore::check(path, id, batches.key.expose());
            add(found.map_err(|_| managed::foreign("FORGEBENCH_BATCH_STORAGE_KEY")));
        }
    }
    for line in unserved(config, None) {
        note(line);
    }
    problems
}
