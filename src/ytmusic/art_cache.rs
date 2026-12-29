use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use image::imageops::FilterType;
use lru::LruCache;
use reqwest::Client;
use tracing::debug;

use crate::state::AlbumArtRgba;

pub const ART_SIZE: u32 = 128;

pub const MAX_ART_CACHE_ITEMS: usize = 20;
pub const MAX_ART_BYTES: usize = 5 * 1024 * 1024;
const MAX_ART_DIMENSION: u32 = 4096;
const MAX_ART_DECODE_ALLOC: u64 = 32 * 1024 * 1024;

#[derive(Clone)]
pub struct ArtCache {
    client: Client,
    cache: Arc<Mutex<LruCache<String, AlbumArtRgba>>>,
}

impl ArtCache {
    pub fn new(client: Client) -> Self {
        Self::with_capacity(client, MAX_ART_CACHE_ITEMS)
    }

    pub fn with_capacity(client: Client, capacity: usize) -> Self {
        let cap = NonZeroUsize::new(capacity.max(1)).expect("capacity >= 1");
        Self {
            client,
            cache: Arc::new(Mutex::new(LruCache::new(cap))),
        }
    }

    pub fn get_cached(&self, url: &str) -> Option<AlbumArtRgba> {
        self.cache.lock().ok()?.get(url).cloned()
    }

    pub async fn get_or_fetch(&self, url: &str) -> Result<AlbumArtRgba> {
        if url.trim().is_empty() {
            anyhow::bail!("Thumbnail URL is empty");
        }

        if !url.starts_with("https://") {
            anyhow::bail!("Thumbnail URL must use HTTPS");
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

        if let Some(len) = response.content_length() {
            if len > MAX_ART_BYTES as u64 {
                anyhow::bail!("Thumbnail exceeds max size ({len} bytes)");
            }
        }

        let mut bytes = Vec::new();
        let mut resp = response;
        while let Some(chunk) = resp
            .chunk()
            .await
            .context("Failed to read thumbnail response body")?
        {
            if bytes.len().saturating_add(chunk.len()) > MAX_ART_BYTES {
                anyhow::bail!("Thumbnail exceeds max size ({MAX_ART_BYTES} bytes)");
            }
            bytes.extend_from_slice(&chunk);
        }

        let art = tokio::task::spawn_blocking(move || downscale_to_rgba128(&bytes))
            .await
            .context("Thumbnail decode task panicked")??;

        if let Ok(mut guard) = self.cache.lock() {
            guard.put(url.to_string(), art.clone());
        }
        debug!("Cached 128x128 album art for {url}");

        Ok(art)
    }
}

pub fn downscale_to_rgba128(raw_bytes: &[u8]) -> Result<AlbumArtRgba> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(raw_bytes))
        .with_guessed_format()
        .context("Failed to detect thumbnail image format")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_ART_DIMENSION);
    limits.max_image_height = Some(MAX_ART_DIMENSION);
    limits.max_alloc = Some(MAX_ART_DECODE_ALLOC);
    reader.limits(limits);

    let img = reader
        .decode()
        .context("Failed to decode thumbnail image")?;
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
            cache
                .cache
                .lock()
                .unwrap()
                .put(format!("https://example.com/{i}.jpg"), dummy_art(i));
        }

        assert_eq!(cache.cache.lock().unwrap().len(), MAX_ART_CACHE_ITEMS);

        for i in 0..5u8 {
            assert!(cache
                .get_cached(&format!("https://example.com/{i}.jpg"))
                .is_none());
        }

        for i in 5..25u8 {
            assert!(cache
                .get_cached(&format!("https://example.com/{i}.jpg"))
                .is_some());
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
