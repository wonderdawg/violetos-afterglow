//! Async background TMDB JPEG poster & backdrop loader with LRU memory cache.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use violet::{rgb, Canvas, Rect};

use crate::net;

#[derive(Clone)]
pub struct Img {
    pub w: u32,
    pub h: u32,
    pub px: Arc<Vec<u32>>,
}

const MAX_CACHED: usize = 42;

pub struct ImageCache {
    map: Arc<Mutex<HashMap<String, Img>>>,
    order: Arc<Mutex<VecDeque<String>>>,
    pending: Arc<Mutex<HashSet<String>>>,
    queue: Arc<Mutex<VecDeque<String>>>,
    pub dirty: Arc<AtomicBool>,
}

impl ImageCache {
    pub fn new() -> Self {
        let map: Arc<Mutex<HashMap<String, Img>>> = Arc::new(Mutex::new(HashMap::new()));
        let order: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let pending: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));
        let queue: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::new()));
        let dirty = Arc::new(AtomicBool::new(false));

        // 2 background fetcher threads so posters load rapidly in parallel.
        for _ in 0..2 {
            let (map, order, pending, queue, dirty) = (
                map.clone(),
                order.clone(),
                pending.clone(),
                queue.clone(),
                dirty.clone(),
            );
            thread::spawn(move || loop {
                let next = queue.lock().unwrap().pop_front();
                let Some(url) = next else {
                    thread::sleep(Duration::from_millis(60));
                    continue;
                };
                if let Some(img) = fetch_jpeg(&url) {
                    let mut m = map.lock().unwrap();
                    let mut o = order.lock().unwrap();
                    while o.len() >= MAX_CACHED {
                        if let Some(old) = o.pop_front() {
                            m.remove(&old);
                        }
                    }
                    o.push_back(url.clone());
                    m.insert(url.clone(), img);
                    dirty.store(true, Relaxed);
                }
                pending.lock().unwrap().remove(&url);
            });
        }

        Self {
            map,
            order,
            pending,
            queue,
            dirty,
        }
    }

    pub fn get(&self, url: &str) -> Option<Img> {
        if let Some(img) = self.map.lock().unwrap().get(url).cloned() {
            return Some(img);
        }
        let mut p = self.pending.lock().unwrap();
        if p.insert(url.to_string()) {
            let mut q = self.queue.lock().unwrap();
            if q.len() < 48 {
                q.push_back(url.to_string());
            } else {
                p.remove(url);
            }
        }
        None
    }

    pub fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Relaxed)
    }

    pub fn clear(&self) {
        self.map.lock().unwrap().clear();
        self.order.lock().unwrap().clear();
        self.queue.lock().unwrap().clear();
        self.pending.lock().unwrap().clear();
    }
}

fn fetch_jpeg(url: &str) -> Option<Img> {
    let resp = net::get_timeout(url, &[("User-Agent", net::SAFARI_UA)], 12).ok()?;
    if !(200..300).contains(&resp.status) {
        return None;
    }
    let mut dec = jpeg_decoder::Decoder::new(&resp.body[..]);
    let pixels = dec.decode().ok()?;
    let info = dec.info()?;
    let (w, h) = (info.width as usize, info.height as usize);
    if w == 0 || h == 0 {
        return None;
    }
    // Downsample huge backdrops to <= 720px wide to keep RAM & blit super fast.
    let step = if w > 720 { 2 } else { 1 };
    let ow = (w / step).max(1);
    let oh = (h / step).max(1);
    let mut out = Vec::with_capacity(ow * oh);
    match info.pixel_format {
        jpeg_decoder::PixelFormat::RGB24 => {
            for y in 0..oh {
                let sy = y * step;
                for x in 0..ow {
                    let i = (sy * w + x * step) * 3;
                    out.push(rgb(pixels[i], pixels[i + 1], pixels[i + 2]));
                }
            }
        }
        jpeg_decoder::PixelFormat::L8 => {
            for y in 0..oh {
                let sy = y * step;
                for x in 0..ow {
                    let g = pixels[sy * w + x * step];
                    out.push(rgb(g, g, g));
                }
            }
        }
        jpeg_decoder::PixelFormat::CMYK32 => {
            for y in 0..oh {
                let sy = y * step;
                for x in 0..ow {
                    let i = (sy * w + x * step) * 4;
                    let k = pixels[i + 3] as u32;
                    let r = ((255 - pixels[i] as u32) * (255 - k) / 255) as u8;
                    let g = ((255 - pixels[i + 1] as u32) * (255 - k) / 255) as u8;
                    let b = ((255 - pixels[i + 2] as u32) * (255 - k) / 255) as u8;
                    out.push(rgb(r, g, b));
                }
            }
        }
        _ => return None,
    }
    Some(Img {
        w: ow as u32,
        h: oh as u32,
        px: Arc::new(out),
    })
}

/// Blit `img` into `dst` with aspect-fill (center-cropped), clamped to `clip`.
pub fn blit_cover(c: &mut Canvas, img: &Img, dst: Rect, clip: Rect) {
    let dw = dst.width();
    let dh = dst.height();
    if dw <= 0 || dh <= 0 || img.w == 0 || img.h == 0 {
        return;
    }
    let x0 = dst.x0.max(clip.x0).max(0);
    let x1 = dst.x1.min(clip.x1).min(c.w as i32);
    let y0 = dst.y0.max(clip.y0).max(0);
    let y1 = dst.y1.min(clip.y1).min(c.h as i32);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let sw = img.w as f32;
    let sh = img.h as f32;
    let scale = (dw as f32 / sw).max(dh as f32 / sh);
    let src_vis_w = dw as f32 / scale;
    let src_vis_h = dh as f32 / scale;
    let src_x0 = (sw - src_vis_w) * 0.5;
    let src_y0 = (sh - src_vis_h) * 0.5;

    let cw = c.w;
    let iw = img.w as usize;
    let ih = img.h as usize;
    let src_px = &img.px;

    for y in y0..y1 {
        let sy = (src_y0 + (y - dst.y0) as f32 / scale) as usize;
        let sy = sy.min(ih - 1);
        let src_row = sy * iw;
        let dst_row = y as usize * cw;
        for x in x0..x1 {
            let sx = (src_x0 + (x - dst.x0) as f32 / scale) as usize;
            let sx = sx.min(iw - 1);
            c.px[dst_row + x as usize] = src_px[src_row + sx];
        }
    }
}
