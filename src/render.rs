//! Single-slot latest-wins mailbox, byte-bounded cache and cancellable Poppler jobs.
use crate::{
    document::{Document, DocumentKind},
    view::{crop_bounds, Viewport},
};
use anyhow::{Context, Result};
use image::{DynamicImage, ImageReader, Limits};
use lru::LruCache;
use std::{
    io::{BufReader, Seek, SeekFrom},
    num::NonZeroUsize,
    path::Path,
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc::SyncSender,
        Arc, Condvar, Mutex,
    },
    thread,
};

#[derive(Clone, Copy, Hash, PartialEq, Eq, Debug)]
struct Key {
    revision: u64,
    page: u32,
    width: u32,
}
struct Cache {
    images: LruCache<Key, Arc<DynamicImage>>,
    bytes: usize,
    limit: usize,
}
impl Cache {
    fn new(limit: usize) -> Self {
        Self {
            images: LruCache::new(NonZeroUsize::new(64).unwrap()),
            bytes: 0,
            limit,
        }
    }
    // Release old speculation as navigation advances. Preserve the visible
    // raster, nearby pages and nearby zoom levels, but don't let distant pages
    // permanently fill the budget and prevent forward prefetch.
    fn retain_window(&mut self, current: Key) {
        let obsolete: Vec<_> = self
            .images
            .iter()
            .map(|(&key, _)| key)
            .filter(|key| {
                key.revision != current.revision
                    || key.page.abs_diff(current.page) > 6
                    || (key.width != current.width && key.page != current.page)
            })
            .collect();
        for key in obsolete {
            if let Some(image) = self.images.pop(&key) {
                self.bytes -= image.as_bytes().len();
            }
        }
    }
    // Speculation must never evict a useful raster, especially the visible page.
    fn insert_prefetched(&mut self, key: Key, image: Arc<DynamicImage>) {
        if !self.images.contains(&key)
            && self.images.len() < 64
            && self.bytes.saturating_add(image.as_bytes().len()) <= self.limit
        {
            self.insert(key, image);
        }
    }
    fn insert(&mut self, key: Key, image: Arc<DynamicImage>) {
        if let Some(old) = self.images.pop(&key) {
            self.bytes -= old.as_bytes().len();
        }
        let size = image.as_bytes().len();
        if size > self.limit {
            return;
        }
        while self.bytes + size > self.limit || self.images.len() == 64 {
            if let Some((_, old)) = self.images.pop_lru() {
                self.bytes -= old.as_bytes().len();
            } else {
                break;
            }
        }
        self.bytes += size;
        self.images.put(key, image);
    }
}
#[derive(Clone)]
pub struct Request {
    pub generation: u64,
    pub doc: Arc<Document>,
    pub page: u32,
    pub width: u32,
    pub viewport: Viewport,
    pub x: u32,
    pub y: u32,
    pub destination: Option<crate::links::Destination>,
}
pub struct Completed {
    pub geometry: Option<crate::links::RenderGeometry>,
    pub generation: u64,
    pub image: Result<DynamicImage, String>,
}
struct Hint {
    doc: Arc<Document>,
    page: u32,
    width: u32,
}
#[derive(Default)]
struct Mailbox {
    latest: Option<Request>,
    hint: Option<Hint>,
    closed: bool,
}
pub struct Renderer {
    inbox: Arc<(Mutex<Mailbox>, Condvar)>,
    generation: Arc<AtomicU64>,
    raster_key: Arc<Mutex<Option<Key>>>,
    stopped: Arc<AtomicBool>,
    cache: Arc<Mutex<Cache>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Renderer {
    pub fn new(tx: SyncSender<Completed>) -> Result<Self> {
        let inbox = Arc::new((Mutex::new(Mailbox::default()), Condvar::new()));
        let generation = Arc::new(AtomicU64::new(0));
        let stopped = Arc::new(AtomicBool::new(false));
        let raster_key = Arc::new(Mutex::new(None));
        let desired_raster = raster_key.clone();
        let hint_pending = Arc::new(AtomicUsize::new(0));
        let prefetch_busy = Arc::new(AtomicBool::new(false));
        let cache: Arc<Mutex<Cache>> = Arc::new(Mutex::new(Cache::new(256 * 1024 * 1024)));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .thread_name(|i| format!("leafview-raster-{i}"))
            .build()?;
        let (wi, wg, ws, wp, wc) = (
            inbox.clone(),
            generation.clone(),
            stopped.clone(),
            hint_pending.clone(),
            cache.clone(),
        );
        let worker = thread::spawn(move || {
            loop {
                let (request, hint) = {
                    let (lock, cv) = &*wi;
                    let mut slot = lock.lock().unwrap();
                    while slot.latest.is_none() && slot.hint.is_none() && !slot.closed {
                        slot = cv.wait(slot).unwrap();
                    }
                    if slot.closed {
                        break;
                    }
                    // Visible pages always preempt hints; the hint stays queued.
                    let request = slot.latest.take();
                    let hint = if request.is_none() {
                        slot.hint.take()
                    } else {
                        None
                    };
                    (request, hint)
                };
                let Some(req) = request else {
                    // Warm a hovered internal destination off the critical path.
                    if let Some(hint) = hint {
                        if ws.load(Ordering::SeqCst) || wp.load(Ordering::SeqCst) >= 1 {
                            continue;
                        }
                        let key = Key {
                            revision: hint.doc.id,
                            page: hint.page,
                            width: hint.width,
                        };
                        if wc.lock().unwrap().images.contains(&key) {
                            continue;
                        }
                        wp.fetch_add(1, Ordering::SeqCst);
                        let (cache, stopped, pending, doc, generation) =
                            (wc.clone(), ws.clone(), wp.clone(), hint.doc, wg.clone());
                        let started_generation = generation.load(Ordering::SeqCst);
                        pool.spawn(move || {
                            let cancelled = || {
                                stopped.load(Ordering::SeqCst)
                                    || generation.load(Ordering::SeqCst) != started_generation
                            };
                            if let Ok(image) = rasterize(
                                doc.kind,
                                doc.snapshot_path(),
                                key.page,
                                key.width,
                                cancelled,
                            ) {
                                if !cancelled() {
                                    cache
                                        .lock()
                                        .unwrap()
                                        .insert_prefetched(key, Arc::new(image));
                                }
                            }
                            pending.fetch_sub(1, Ordering::SeqCst);
                        });
                    }
                    continue;
                };
                let cancelled =
                    || ws.load(Ordering::SeqCst) || wg.load(Ordering::SeqCst) != req.generation;
                if cancelled() {
                    continue;
                }
                let key = Key {
                    revision: req.doc.id,
                    page: req.page,
                    width: req.width,
                };
                // Scrolling changes the crop, not the raster. Let Poppler finish
                // useful work for the latest page/width even when its crop is
                // superseded; otherwise key-repeat can starve a cache miss forever.
                let raster_cancelled =
                    || ws.load(Ordering::SeqCst) || *desired_raster.lock().unwrap() != Some(key);
                let result =
                    cached(&wc, key, req.doc.kind, req.doc.snapshot_path(), &raster_cancelled)
                        .map(|r| {
                        let (sx, sy) = req.destination.as_ref().map_or((req.x, req.y), |d| {
                            d.offsets((r.width(), r.height()), (req.x, req.y))
                        });
                        let (x, y, w, h) = crop_bounds(r.width(), r.height(), req.viewport, sx, sy);
                        let geometry = crate::links::RenderGeometry {
                            document_id: req.doc.id,
                            revision: req.doc.revision,
                            page: req.page,
                            generation: req.generation,
                            raster: (r.width(), r.height()),
                            crop: (x, y, w, h),
                            links: req
                                .doc
                                .links
                                .pages
                                .get(req.page as usize)
                                .cloned()
                                .flatten(),
                        };
                        (r.crop_imm(x, y, w, h), x, y, geometry)
                    });
                if cancelled() {
                    continue;
                }
                let success = result.is_ok();
                let (image, geometry) = match result {
                    Ok((img, _, _, geometry)) => (Ok(img), Some(geometry)),
                    Err(e) => (Err(format!("{e:#}")), None),
                };
                // A full result slot is harmless: the UI will drain it and reschedule.
                // Retrying is cancellable and cannot block shutdown.
                let mut completed = Completed {
                    geometry,
                    generation: req.generation,
                    image,
                };
                loop {
                    match tx.try_send(completed) {
                        Ok(()) => break,
                        Err(std::sync::mpsc::TrySendError::Full(value)) => {
                            completed = value;
                            if cancelled() {
                                break;
                            }
                            thread::sleep(std::time::Duration::from_millis(5));
                        }
                        Err(_) => return,
                    }
                }
                if !success || cancelled() {
                    continue;
                }
                // Release obsolete speculative rasters to make room as the window moves.
                {
                    wc.lock().unwrap().retain_window(key);
                }
                // Never block the foreground mailbox on speculation. Two bounded
                // background workers can run Poppler alongside the visible render.
                // A new request cancels obsolete work; only one batch is queued.
                if !prefetch_busy.swap(true, Ordering::SeqCst) {
                    let (cache, stopped, desired, busy) = (
                        wc.clone(),
                        ws.clone(),
                        desired_raster.clone(),
                        prefetch_busy.clone(),
                    );
                    pool.spawn(move || {
                        let cancelled = || {
                            stopped.load(Ordering::SeqCst)
                                || desired.lock().unwrap().is_none_or(|current| {
                                    current.revision != key.revision || current.width != key.width
                                })
                        };
                        let mut attempted = std::collections::HashSet::new();
                        let mut center = key;
                        while !cancelled() {
                            let Some(current) = *desired.lock().unwrap() else {
                                break;
                            };
                            if current != center {
                                center = current;
                                attempted.clear();
                                cache.lock().unwrap().retain_window(center);
                            }
                            // Re-evaluate after every pair, not only after an
                            // entire batch around an obsolete page completes.
                            let pair: Vec<_> =
                                speculative_keys(center, req.doc.pages, req.viewport.width)
                                    .into_iter()
                                    .filter(|target| !attempted.contains(target))
                                    .take(2)
                                    .collect();
                            if pair.is_empty() {
                                break;
                            }
                            attempted.extend(pair.iter().copied());
                            rayon::scope(|scope| {
                                for &target in &pair {
                                    let (cache, cancelled, path, kind) =
                                        (&cache, &cancelled, req.doc.snapshot_path(), req.doc.kind);
                                    scope.spawn(move |_| {
                                        let _ = prefetch(cache, target, center, kind, path, cancelled);
                                    });
                                }
                            });
                        }
                        busy.store(false, Ordering::SeqCst);
                    });
                }
            }
        });
        Ok(Self {
            inbox,
            generation,
            raster_key,
            stopped,
            cache,
            worker: Some(worker),
        })
    }
    pub fn request(&self, mut request: Request) {
        *self.raster_key.lock().unwrap() = Some(Key {
            revision: request.doc.id,
            page: request.page,
            width: request.width,
        });
        request.generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (lock, cv) = &*self.inbox;
        let mut slot = lock.lock().unwrap();
        slot.latest = Some(request);
        cv.notify_one();
    }
    /// Invalidate rendering immediately, including when a replacement is debounced.
    pub fn invalidate(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        *self.raster_key.lock().unwrap() = None;
        let (lock, _) = &*self.inbox;
        let mut mailbox = lock.lock().unwrap();
        mailbox.latest = None;
        mailbox.hint = None;
    }
    pub fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }
    pub fn hint(&self, doc: Arc<Document>, page: u32, width: u32) {
        let key = Key {
            revision: doc.id,
            page,
            width,
        };
        if self.cache.lock().unwrap().images.contains(&key) {
            return;
        }
        let (lock, cv) = &*self.inbox;
        let mut slot = lock.lock().unwrap();
        slot.hint = Some(Hint { doc, page, width });
        cv.notify_one();
    }
    #[cfg(test)]
    fn cache_contains(&self, revision: u64, page: u32, width: u32) -> bool {
        self.cache.lock().unwrap().images.contains(&Key {
            revision,
            page,
            width,
        })
    }
}
impl Drop for Renderer {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::SeqCst);
        let (lock, cv) = &*self.inbox;
        {
            let mut slot = lock.lock().unwrap();
            slot.closed = true;
            slot.latest = None;
            slot.hint = None;
            cv.notify_all();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
fn neighbors(page: u32, pages: u32, distance: u32) -> [Option<u32>; 2] {
    [
        page.checked_add(distance).filter(|&p| p < pages),
        page.checked_sub(distance),
    ]
}

fn speculative_keys(key: Key, pages: u32, viewport_width: u32) -> Vec<Key> {
    let mut targets = Vec::new();
    // Navigation first. Speculative zoom must not delay the next PDF pages.
    for distance in 1..=6 {
        for page in neighbors(key.page, pages, distance).into_iter().flatten() {
            targets.push(Key { page, ..key });
        }
    }
    let step = ((viewport_width as f64 * 0.05).round() as u32).max(1);
    let min_width = (viewport_width / 2).clamp(100, 3400);
    let max_width = viewport_width.saturating_mul(3).clamp(100, 3400);
    for width in [
        key.width.saturating_add(step).min(max_width),
        key.width.saturating_sub(step).max(min_width),
    ] {
        if width != key.width {
            targets.push(Key { width, ..key });
        }
    }
    targets
}

fn prefetch(
    cache: &Mutex<Cache>,
    key: Key,
    current: Key,
    kind: DocumentKind,
    path: &Path,
    cancelled: &(impl Fn() -> bool + Sync),
) -> Result<()> {
    if cancelled() {
        return Ok(());
    }
    {
        let cache = cache.lock().unwrap();
        if cache.images.contains(&key) {
            return Ok(());
        }
        // Use the current raster as a conservative estimate before doing work.
        // Exact admission below also handles mixed-size/orientation pages.
        let estimate = cache.images.peek(&current).map_or(0, |img| {
            let ratio = key.width as f64 / current.width.max(1) as f64;
            (img.as_bytes().len() as f64 * ratio * ratio).ceil() as usize
        });
        if cache.images.len() == 64 || cache.bytes.saturating_add(estimate) > cache.limit {
            return Ok(());
        }
    }
    let image = Arc::new(rasterize(kind, path, key.page, key.width, cancelled)?);
    if !cancelled() {
        cache.lock().unwrap().insert_prefetched(key, image);
    }
    Ok(())
}

fn cached(
    cache: &Mutex<Cache>,
    key: Key,
    kind: DocumentKind,
    path: &Path,
    cancelled: &(impl Fn() -> bool + Sync),
) -> Result<Arc<DynamicImage>> {
    if let Some(image) = cache.lock().unwrap().images.get(&key).cloned() {
        return Ok(image);
    }
    let started = std::time::Instant::now();
    let image = Arc::new(rasterize(kind, path, key.page, key.width, cancelled)?);
    if std::env::var_os("LEAFVIEW_PERF").is_some() {
        crate::diagnostics::log(format_args!(
            "leafview raster page={} width={} elapsed_ms={:.2}",
            key.page + 1,
            key.width,
            started.elapsed().as_secs_f64() * 1000.
        ));
    }
    if !cancelled() {
        cache.lock().unwrap().insert(key, image.clone());
    }
    Ok(image)
}
fn rasterize(
    kind: DocumentKind,
    path: &Path,
    page: u32,
    width: u32,
    cancelled: impl Fn() -> bool,
) -> Result<DynamicImage> {
    match kind {
        DocumentKind::Image(image) => crate::images::rasterize(image, path, width, cancelled),
        DocumentKind::Pdf => rasterize_pdf(path, page, width, cancelled),
    }
}
fn rasterize_pdf(
    path: &Path,
    page: u32,
    width: u32,
    cancelled: impl Fn() -> bool,
) -> Result<DynamicImage> {
    let page = page.checked_add(1).context("page overflow")?.to_string();
    let mut command = Command::new("pdftoppm");
    command
        .args([
            "-f",
            &page,
            "-l",
            &page,
            "-singlefile",
            "-scale-to-x",
            &width.clamp(100, 3400).to_string(),
            "-scale-to-y",
            "-1",
        ])
        .arg(path);
    let mut output = crate::process::run(&mut command, 80 * 1024 * 1024, &cancelled)?;
    output.seek(SeekFrom::Start(0))?;
    let mut reader = ImageReader::new(BufReader::new(output)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(3400);
    limits.max_image_height = Some(12000);
    limits.max_alloc = Some(96 * 1024 * 1024);
    reader.limits(limits);
    reader.decode().context("decode bounded Poppler PPM")
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn sliding_window_releases_budget_for_new_neighbors() {
        let image = Arc::new(DynamicImage::new_rgb8(10, 10));
        let size = image.as_bytes().len();
        let key = Key {
            revision: 1,
            page: 0,
            width: 100,
        };
        let mut cache = Cache::new(size * 7);
        for page in 0..7 {
            cache.insert_prefetched(Key { page, ..key }, image.clone());
        }
        assert_eq!(cache.bytes, size * 7);
        let current = Key { page: 10, ..key };
        cache.retain_window(current);
        assert_eq!(cache.bytes, size * 3);
        cache.insert(current, image.clone());
        cache.insert_prefetched(Key { page: 11, ..key }, image.clone());
        assert!(cache.images.contains(&current));
        assert!(cache.images.contains(&Key { page: 11, ..key }));
        assert!(!cache.images.contains(&key));
        cache.retain_window(Key {
            revision: 2,
            ..current
        });
        assert_eq!(cache.bytes, 0);
    }

    #[test]
    fn page_prefetch_precedes_speculative_zoom() {
        let key = Key {
            revision: 1,
            page: 10,
            width: 800,
        };
        let targets = speculative_keys(key, 30, 800);
        assert_eq!(targets[0], Key { page: 11, ..key });
        assert_eq!(targets[1], Key { page: 9, ..key });
        assert!(targets[..12].iter().all(|target| target.width == 800));
        assert!(targets[12..].iter().all(|target| target.page == 10));
    }

    #[test]
    fn prefetch_bounds_and_budget() {
        assert_eq!(neighbors(0, 10, 1), [Some(1), None]);
        assert_eq!(neighbors(9, 10, 3), [None, Some(6)]);
        assert_eq!(neighbors(4, 10, 3), [Some(7), Some(1)]);
        assert_eq!(neighbors(u32::MAX, u32::MAX, 1), [None, Some(u32::MAX - 1)]);
        let img = Arc::new(DynamicImage::new_rgb8(10, 10));
        let size = img.as_bytes().len();
        let key = Key {
            revision: 1,
            page: 0,
            width: 10,
        };
        let mut cache = Cache::new(size * 7);
        cache.insert(key, img.clone());
        for page in 1..10 {
            cache.insert_prefetched(Key { page, ..key }, img.clone());
        }
        assert_eq!(cache.images.len(), 7);
        assert_eq!(cache.bytes, size * 7);
        assert!(cache.images.contains(&key));
        assert!(cache.images.contains(&Key { page: 1, ..key }));
        assert!(!cache.images.contains(&Key { page: 7, ..key }));
    }
    #[test]
    #[ignore = "set LEAFVIEW_BENCH_PDF to a local PDF; measures real rendering and transport"]
    fn profile_real_pdf() {
        use std::time::Instant;
        let path = std::path::PathBuf::from(
            std::env::var_os("LEAFVIEW_BENCH_PDF").expect("LEAFVIEW_BENCH_PDF"),
        );
        let started = Instant::now();
        let doc = Document::open(&path, 987).unwrap();
        println!("open: {:?}", started.elapsed());
        let cache = Mutex::new(Cache::new(256 * 1024 * 1024));
        for page in [0, 14.min(doc.pages - 1), 28.min(doc.pages - 1)] {
            let key = Key {
                revision: 987,
                page,
                width: 1800,
            };
            let started = Instant::now();
            let raster = cached(&cache, key, doc.kind, doc.snapshot_path(), &|| false).unwrap();
            let cold = started.elapsed();
            let started = Instant::now();
            let _ = cached(&cache, key, doc.kind, doc.snapshot_path(), &|| false).unwrap();
            let warm = started.elapsed();
            let started = Instant::now();
            let crop = raster.crop_imm(0, 0, raster.width(), raster.height().min(900));
            let crop_time = started.elapsed();
            let started = Instant::now();
            let encoded = crate::kitty::KittyImage::new(
                crop,
                ratatui::layout::Size::new(100, 30),
                123,
                false,
            )
            .unwrap();
            let encode_time = started.elapsed();
            let started = Instant::now();
            let _ = encoded.replay();
            println!("page={} raster={cold:?} cached={warm:?} crop={crop_time:?} encode={encode_time:?} encoded_bytes={} replay={:?}", page + 1, encoded.encoded_len(), started.elapsed());
        }
    }

    fn fixture() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sample.pdf")
    }
    #[test]
    #[ignore = "generate /tmp/leafview-bench using scripts/make-bench-fixtures.py first"]
    fn profile_synthetic_pdfs() {
        use std::time::Instant;
        for name in ["small", "long", "vector", "raster", "math"] {
            let path = std::path::PathBuf::from(format!("/tmp/leafview-bench/{name}.pdf"));
            let start = Instant::now();
            let doc = Document::open(&path, 1).unwrap();
            let open = start.elapsed();
            let cache = Mutex::new(Cache::new(96 * 1024 * 1024));
            let key = Key {
                revision: 1,
                page: 0,
                width: 1000,
            };
            let start = Instant::now();
            let raster = cached(&cache, key, doc.kind, doc.snapshot_path(), &|| false).unwrap();
            let render_decode = start.elapsed();
            let start = Instant::now();
            for _ in 0..1000 {
                assert!(Arc::ptr_eq(
                    &raster,
                    &cached(&cache, key, doc.kind, doc.snapshot_path(), &|| false).unwrap()
                ));
            }
            let hits = start.elapsed();
            let start = Instant::now();
            let crop = raster.crop_imm(0, 0, 1000, raster.height().min(700));
            let crop_time = start.elapsed();
            let start = Instant::now();
            let _ = ratatui_image::protocol::kitty::Kitty::new(
                crop,
                ratatui::layout::Size::new(100, 35),
                123,
                false,
            )
            .unwrap();
            println!("{name}: pages={} open={open:?} render+decode={render_decode:?} 1000 cache hits={hits:?} crop={crop_time:?} kitty encode={:?}",doc.pages,start.elapsed());
        }
    }
    #[test]
    fn annotation_geometry_matches_poppler_pixels() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/links.pdf");
        let index = crate::links::LinkIndex::extract(&path).unwrap();
        for page in [0, 2, 3, 4] {
            let raster = rasterize(DocumentKind::Pdf, &path, page, 600, || false)
                .unwrap()
                .to_rgb8();
            let links = index.pages[page as usize].as_ref().unwrap();
            let r = links.links[0].bounds;
            let (u, v) = links
                .space
                .to_display((r.x0 + r.x1) / 2., (r.y0 + r.y1) / 2.);
            let p = raster.get_pixel(
                (u * raster.width() as f64) as u32,
                (v * raster.height() as f64) as u32,
            );
            assert!(
                p[0] > 240 && p[1] < 20 && p[2] < 20,
                "rotation {}: {p:?}",
                links.space.rotation
            );
        }
    }
    #[test]
    fn raster_and_cache() {
        let img = Arc::new(rasterize(DocumentKind::Pdf, &fixture(), 1, 800, || false).unwrap());
        assert_eq!(img.width(), 800);
        assert!(img.height() > 800);
        let size = img.as_bytes().len();
        let mut cache = Cache::new(size);
        let key = Key {
            revision: 1,
            page: 0,
            width: 800,
        };
        cache.insert(key, img.clone());
        cache.insert(Key { page: 1, ..key }, img);
        assert_eq!(cache.bytes, size);
        assert!(!cache.images.contains(&key));
    }
    #[test]
    fn snapshots_with_equal_revision_have_distinct_raster_keys() {
        let a = Document::open(&fixture(), 7).unwrap();
        let b = Document::open(&fixture(), 7).unwrap();
        assert_ne!(a.id, b.id);
        let mut cache = Cache::new(1024);
        let red = Arc::new(DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            2,
            2,
            image::Rgb([255, 0, 0]),
        )));
        let blue = Arc::new(DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
            2,
            2,
            image::Rgb([0, 0, 255]),
        )));
        let ka = Key {
            revision: a.id,
            page: 0,
            width: 2,
        };
        let kb = Key {
            revision: b.id,
            page: 0,
            width: 2,
        };
        cache.insert(ka, red);
        cache.insert(kb, blue);
        assert_ne!(
            cache.images.get(&ka).unwrap().to_rgb8(),
            cache.images.get(&kb).unwrap().to_rgb8()
        );
    }
    #[test]
    fn invalidate_blocks_a_completed_old_document() {
        let doc = Arc::new(Document::open(&fixture(), 1).unwrap());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let renderer = Renderer::new(tx).unwrap();
        renderer.request(Request {
            generation: 0,
            doc,
            page: 0,
            width: 200,
            viewport: Viewport {
                width: 200,
                height: 300,
            },
            x: 0,
            y: 0,
            destination: None,
        });
        let result = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        renderer.invalidate();
        assert_ne!(result.generation, renderer.current_generation());
    }
    #[test]
    fn latest_wins_and_shutdown() {
        let doc = Arc::new(Document::open(&fixture(), 1).unwrap());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let renderer = Renderer::new(tx).unwrap();
        for i in 0..1000 {
            renderer.request(Request {
                generation: 0,
                destination: None,
                doc: doc.clone(),
                page: i % 3,
                width: 400,
                viewport: Viewport {
                    width: 400,
                    height: 600,
                },
                x: 0,
                y: 0,
            });
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let result = rx
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if result.generation == renderer.current_generation() {
                assert!(result.image.is_ok());
                break;
            }
        }
        let start = std::time::Instant::now();
        drop(renderer);
        assert!(start.elapsed() < std::time::Duration::from_secs(2));
    }
    #[test]
    fn scroll_requests_preserve_raster_work() {
        use std::time::{Duration, Instant};
        let doc = Arc::new(Document::open(&fixture(), 1).unwrap());
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let renderer = Renderer::new(tx).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut y = 0;
        while !renderer.cache_contains(doc.id, 0, 1800) {
            assert!(Instant::now() < deadline, "scrolling starved raster cache");
            renderer.request(Request {
                generation: 0,
                destination: None,
                doc: doc.clone(),
                page: 0,
                width: 1800,
                viewport: Viewport {
                    width: 800,
                    height: 600,
                },
                x: 0,
                y,
            });
            y += 1;
            thread::sleep(Duration::from_millis(2));
        }
    }
    #[test]
    fn background_prefetch_warms_pages_and_zoom() {
        use std::time::{Duration, Instant};
        let doc = Arc::new(Document::open(&fixture(), 1).unwrap());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let renderer = Renderer::new(tx).unwrap();
        let mut request = Request {
            generation: 0,
            destination: None,
            doc: doc.clone(),
            page: 0,
            width: 800,
            viewport: Viewport {
                width: 800,
                height: 600,
            },
            x: 0,
            y: 0,
        };
        let start = Instant::now();
        renderer.request(request.clone());
        assert!(rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .image
            .is_ok());
        let cold = start.elapsed();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !renderer.cache_contains(doc.id, 0, 840) || !renderer.cache_contains(doc.id, 1, 800) {
            assert!(Instant::now() < deadline, "page/zoom prefetch missing");
            thread::sleep(Duration::from_millis(5));
        }
        request.width = 840;
        let start = Instant::now();
        renderer.request(request);
        assert!(rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .image
            .is_ok());
        println!(
            "foreground cold raster+crop: {cold:?}; prefetched +5% zoom+crop: {:?}",
            start.elapsed()
        );
    }
    #[test]
    fn image_document_renders_through_renderer() {
        use std::time::Duration;
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/photo.jpg");
        let doc = Arc::new(Document::open(&path, 1).unwrap());
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let renderer = Renderer::new(tx).unwrap();
        renderer.request(Request {
            generation: 0,
            destination: None,
            doc,
            page: 0,
            width: 100,
            viewport: Viewport {
                width: 100,
                height: 75,
            },
            x: 0,
            y: 0,
        });
        let result = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let image = result.image.expect("image rasterizes");
        assert_eq!((image.width(), image.height()), (100, 75));
        drop(renderer);
    }
    #[test]
    fn hover_hint_warms_cache() {
        use std::time::{Duration, Instant};
        let doc = Arc::new(Document::open(&fixture(), 1).unwrap());
        let (tx, _rx) = std::sync::mpsc::sync_channel(1);
        let renderer = Renderer::new(tx).unwrap();
        renderer.hint(doc.clone(), 2, 400);
        let deadline = Instant::now() + Duration::from_secs(15);
        while !renderer.cache_contains(doc.id, 2, 400) {
            assert!(Instant::now() < deadline, "hint did not warm the cache");
            thread::sleep(Duration::from_millis(10));
        }
        drop(renderer);
    }
}
