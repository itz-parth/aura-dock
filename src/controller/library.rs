use std::sync::Arc;

use tokio::sync::mpsc;

use crate::audio::QueueManager;
use crate::state::UiState;
use crate::ytmusic::art_cache::ArtCache;

use super::{ControllerMsg, MAX_SEARCH_ART_ENTRIES};

pub(super) fn sync_queue_to_state(
    q: &QueueManager,
    s: &mut UiState,
    art_cache: &Arc<ArtCache>,
    internal_tx: &mpsc::Sender<ControllerMsg>,
) {
    s.queue = q.queue().to_vec();
    s.queue_index = q.queue_index();
    s.shuffle = q.shuffle();
    s.repeat = q.repeat();
    s.up_next_track = q.peek_next().cloned();
    if let Some(next) = &s.up_next_track {
        s.up_next_art = art_cache.get_cached(&next.thumbnail_url);
        if s.up_next_art.is_none() && !next.thumbnail_url.is_empty() {
            let cache = Arc::clone(art_cache);
            let tx = internal_tx.clone();
            let url = next.thumbnail_url.clone();
            tokio::spawn(async move {
                if let Ok(art) = cache.get_or_fetch(&url).await {
                    let _ = tx.send(ControllerMsg::UpNextArtLoaded { url, art }).await;
                }
            });
        }
    } else {
        s.up_next_art = None;
    }
}

pub(super) fn fetch_search_thumbnails(
    urls: Vec<String>,
    s: &mut UiState,
    art_cache: &Arc<ArtCache>,
    internal_tx: &mpsc::Sender<ControllerMsg>,
) {
    s.search_art.clear();
    for url in urls.into_iter().take(MAX_SEARCH_ART_ENTRIES) {
        if url.is_empty() {
            continue;
        }
        if let Some(cached) = art_cache.get_cached(&url) {
            if !s.search_art.iter().any(|(u, _)| u == &url) {
                s.search_art.push((url, cached));
            }
        } else {
            let cache = Arc::clone(art_cache);
            let tx = internal_tx.clone();
            tokio::spawn(async move {
                if let Ok(art) = cache.get_or_fetch(&url).await {
                    let _ = tx.send(ControllerMsg::SearchArtLoaded { url, art }).await;
                }
            });
        }
    }
}
