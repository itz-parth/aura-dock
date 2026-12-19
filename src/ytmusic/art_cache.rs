use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use image::imageops::FilterType;
use lru::LruCache;
use reqwest::Client;
use tracing::debug;

use crate::state::AlbumArtRgba;

/// Target album art dimensions (128x128 RGBA8 = 64 KB per entry).
pub const ART_SIZE: u32 = 128;

/// Maximum number of album art entries retained in memory (~1.28 MB total).
pub const MAX_ART_CACHE_ITEMS: usize = 20;

/// Thread-safe bounded LRU cache for 128x128 RGBA8 album art thumbnails.
#[derive(Clone)]
pub struct ArtCache {
    client: Client,
    cache: Arc<Mutex<LruCache<String, AlbumArtRgba>>>,
}

impl ArtCache {
    /// Creates a new `ArtCache` capped at `MAX_ART_CACHE_ITEMS` (20).
    pub fn new(client: Client) -> Self {
        Self::with_capacity(client, MAX_ART_CACHE_ITEMS)
    }

    /// Creates a new `ArtCache` with a custom capacity (clamped to at least 1).
    pub fn with_capacity(client: Client, capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(1)).expect("capacity >= 1");
        Self {
            client,
            cache: Arc::new(Mutex::new(LruCache::new(cap))),
        }
    }

    /// Returns cached album art for `url` if already present, promoting it to MRU.
    pub fn get_cached(&self, url: &str) -> Option<AlbumArtRgba> {
        self.cache.lock().ok()?.get(url).cloned()
    }

    /// Fetches `url` (or returns cached entry), decodes it, and downscales to 128x128 RGBA8.
    pub async fn get_or_fetch(&self, url: &str) -> Result<AlbumArtRgba> {
        if url.trim().is_empty() {
            anyhow::bail!("Thumbnail URL is empty");
        }

        if let Some(cached) = self.get_cached(url) {
            return Ok(cached);
        }

        let response = self
            .client
            .get(url)
            .send()
            .await
            .with_context(|| format!("Failed to fetch thumbnail from {url}"))?
            .error_for_status()
            .with_context(|| format!("Thumbnail HTTP error for {url}"))?;

        let bytes = response
            .bytes()
            .await
            .context("Failed to read thumbnail response body")?;

        let art = tokio::task::spawn_blocking(move || downscale_to_rgba128(&bytes))
            .await
            .context("Thumbnail decode task panicked")??;

        if let Ok(mut guard) = self.cache.lock() {
            guard.put(url.to_string(), art.clone());
        }
        debug!("Cached 128x128 album art for {url}");

        Ok(art)
    }

    /// Inserts a pre-decoded `AlbumArtRgba` into the LRU cache.
    #[allow(dead_code)]
    pub fn insert(&self, url: impl Into<String>, art: AlbumArtRgba) {
        if let Ok(mut guard) = self.cache.lock() {
            guard.put(url.into(), art);
        }
    }

    /// Returns the number of items currently in the cache.
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.cache.lock().map(|g| g.len()).unwrap_or(0)
    }

    /// Returns `true` if the cache is empty.
    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Clears all cached thumbnails.
    #[allow(dead_code)]
    pub fn clear(&self) {
        if let Ok(mut guard) = self.cache.lock() {
            guard.clear();
        }
    }
}

/// Decodes encoded image bytes (JPEG/PNG/WebP) and downscales to `128x128` RGBA8.
pub fn downscale_to_rgba128(raw_bytes: &[u8]) -> Result<AlbumArtRgba> {
    let img = image::load_from_memory(raw_bytes).context("Failed to decode thumbnail image")?;
    let resized = img.resize_to_fill(ART_SIZE, ART_SIZE, FilterType::Triangle);
    let rgba = resized.to_rgba8();
    let pixels: Arc<[u8]> = Arc::from(rgba.into_raw().into_boxed_slice());

    Ok(AlbumArtRgba {
        width: ART_SIZE,
        height: ART_SIZE,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, RgbaImage};
    use std::io::Cursor;

    fn dummy_art(seed: u8) -> AlbumArtRgba {
        let len = (ART_SIZE * ART_SIZE * 4) as usize;
        AlbumArtRgba {
            width: ART_SIZE,
            height: ART_SIZE,
            pixels: Arc::from(vec![seed; len].into_boxed_slice()),
        }
    }

    #[test]
    fn lru_cache_evicts_above_20_items() {
        let cache = ArtCache::new(Client::new());
        for i in 0..25u8 {
            cache.insert(format!("https://example.com/{i}.jpg"), dummy_art(i));
        }

        assert_eq!(cache.len(), MAX_ART_CACHE_ITEMS);
        // Oldest 5 entries (0..5) should have been evicted.
        for i in 0..5u8 {
            assert!(cache.get_cached(&format!("https://example.com/{i}.jpg")).is_none());
        }
        // Newest 20 entries (5..25) should still be present.
        for i in 5..25u8 {
            assert!(cache.get_cached(&format!("https://example.com/{i}.jpg")).is_some());
        }
    }

    #[test]
    fn downscales_image_to_128x128_rgba8() {
        let src = RgbaImage::from_pixel(320, 200, image::Rgba([10, 20, 30, 255]));
        let mut png_bytes = Vec::new();
        src.write_to(&mut Cursor::new(&mut png_bytes), ImageFormat::Png)
            .expect("encode png");

        let art = downscale_to_rgba128(&png_bytes).expect("downscale");
        assert_eq!(art.width, 128);
        assert_eq!(art.height, 128);
        assert_eq!(art.pixels.len(), 128 * 128 * 4);
    }
}
