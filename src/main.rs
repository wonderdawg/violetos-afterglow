//! Afterglow for VioletOS — standalone personal cinema app (720×1600 touch).
//! Faithful port of the Apple TV Afterglow UI/UX, BingeBang API protocol,
//! and standalone on-device H.264 + AAC HLS playback.
mod api;
mod hls;
mod images;
mod net;
mod player;
mod store;
mod style;

use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use violet::device::{TOUCH_DOWN, TOUCH_MOVE, TOUCH_UP};
use violet::keyboard::{Key, Keyboard};
use violet::{Canvas, Fonts, Rect, Screen, H, W};

use crate::api::{BingeAPI, Episode, Media};
use crate::images::{blit_cover, ImageCache};
use crate::player::{blit_video, PlaybackRequest, VideoPlayer};
use crate::store::Store;
use crate::style::*;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Discover,
    Search,
    MyList,
    Settings,
}

#[derive(Clone)]
struct Shelf {
    title: String,
    items: Vec<Media>,
    scroll_x: i32,
}

enum BgMsg {
    Consent(bool),
    DiscoverLoaded(Result<Vec<Shelf>, String>),
    SearchLoaded(u64, Result<Vec<Media>, String>),
    DetailLoaded(u64, Result<Media, String>),
    EpisodesLoaded(u64, i32, Result<Vec<Episode>, String>),
}

enum ScreenMode {
    Tabs,
    Detail(DetailState),
    Player(PlayerUi),
}

struct DetailState {
    media: Media,
    loading: bool,
    error: Option<String>,
    season: i32,
    episodes: Vec<Episode>,
    ep_loading: bool,
    scroll_y: i32,
    req_id: u64,
}

struct PlayerUi {
    player: VideoPlayer,
    controls_visible: bool,
    controls_until: Instant,
    show_servers: bool,
    last_seq: u64,
    last_saved_sec: u32,
    scrubbing: bool,
    scrub_ms: u32,
    controls_drawn: bool,
}

struct HitAction {
    rect: Rect,
    action: Action,
}

#[derive(Clone)]
enum Action {
    OpenMedia(Media),
    PlayMovie(Media, String, bool), // media, path, from_start
    ToggleSave(Media),
    SelectSeason(i32),
    PlayEpisode(Media, String, String), // media, path, label
    RemoveHistory(String),
    RetryDiscover,
    RetrySearch,
    RetryDetail,
    FocusSearchInput,
    NewSearch,
    EditServiceUrl,
    SaveServiceUrl,
    ToggleLandscape,
    ToggleAudioBoost,
    SwitchServer(usize),
}

struct App {
    store: Store,
    api: BingeAPI,
    images: ImageCache,
    tab: Tab,
    mode: ScreenMode,
    net_allowed: Option<bool>,

    // Discover
    shelves: Vec<Shelf>,
    discover_loading: bool,
    discover_error: Option<String>,
    discover_scroll_y: i32,
    continue_scroll_x: i32,

    // Search
    search_query: String,
    search_results: Vec<Media>,
    search_loading: bool,
    search_error: Option<String>,
    search_done_query: Option<String>,
    search_scroll_y: i32,
    search_kb_open: bool,
    search_req_id: u64,

    // My List
    mylist_scroll_y: i32,

    // Settings
    settings_url_draft: String,
    settings_kb_open: bool,
    settings_status: Option<String>,
    settings_scroll_y: i32,

    // Keyboard & touch tracking
    keyboard: Keyboard,
    touch_active: bool,
    touch_start_x: i32,
    touch_start_y: i32,
    touch_last_x: i32,
    touch_last_y: i32,
    touch_moved: bool,
    drag_horizontal: Option<bool>,
    active_h_shelf: Option<usize>, // usize::MAX = continue watching, 0..N = shelves[i]

    // Hit targets collected during draw
    hits: Vec<HitAction>,
    next_req_id: u64,
    tx: Sender<BgMsg>,
    rx: Receiver<BgMsg>,
    frame_wake: Arc<dyn Fn() + Send + Sync>,
    dirty: bool,
}

impl App {
    fn new(frame_wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let store = Store::load();
        let api = BingeAPI::new(&store.service_url);
        let settings_url_draft = store.service_url.clone();
        let (tx, rx) = mpsc::channel();
        let app = Self {
            store,
            api,
            images: ImageCache::new(),
            tab: Tab::Discover,
            mode: ScreenMode::Tabs,
            net_allowed: None,
            shelves: Vec::new(),
            discover_loading: true,
            discover_error: None,
            discover_scroll_y: 0,
            continue_scroll_x: 0,
            search_query: String::new(),
            search_results: Vec::new(),
            search_loading: false,
            search_error: None,
            search_done_query: None,
            search_scroll_y: 0,
            search_kb_open: true,
            search_req_id: 0,
            mylist_scroll_y: 0,
            settings_url_draft,
            settings_kb_open: false,
            settings_status: None,
            settings_scroll_y: 0,
            keyboard: Keyboard::address(),
            touch_active: false,
            touch_start_x: 0,
            touch_start_y: 0,
            touch_last_x: 0,
            touch_last_y: 0,
            touch_moved: false,
            drag_horizontal: None,
            active_h_shelf: None,
            hits: Vec::new(),
            next_req_id: 1,
            tx,
            rx,
            frame_wake,
            dirty: true,
        };
        app.request_consent();
        app
    }

    fn request_consent(&self) {
        let tx = self.tx.clone();
        thread::spawn(move || {
            for _ in 0..400 {
                let reply = violet::sys("consent net");
                let r = reply.trim();
                if r == "allow" || r.is_empty() {
                    let _ = tx.send(BgMsg::Consent(true));
                    return;
                } else if r == "deny" {
                    let _ = tx.send(BgMsg::Consent(false));
                    return;
                }
                thread::sleep(Duration::from_millis(150));
            }
            let _ = tx.send(BgMsg::Consent(false));
        });
    }

    fn load_discover(&mut self) {
        self.discover_loading = true;
        self.discover_error = None;
        self.dirty = true;
        let api = self.api.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = (|| -> Result<Vec<Shelf>, String> {
                let t_mov = api.list("trending_movie_week", "movie")?;
                let t_tv = api.list("trending_tv_week", "tv").unwrap_or_default();
                let pop = api.list("movie_popular", "movie").unwrap_or_default();
                let top_tv = api.list("tv_top_rated", "tv").unwrap_or_default();
                let mut out = Vec::new();
                if !t_mov.is_empty() {
                    out.push(Shelf { title: "Trending movies".into(), items: t_mov, scroll_x: 0 });
                }
                if !t_tv.is_empty() {
                    out.push(Shelf { title: "Trending series".into(), items: t_tv, scroll_x: 0 });
                }
                if !pop.is_empty() {
                    out.push(Shelf { title: "Popular movies".into(), items: pop, scroll_x: 0 });
                }
                if !top_tv.is_empty() {
                    out.push(Shelf { title: "Top-rated series".into(), items: top_tv, scroll_x: 0 });
                }
                if out.is_empty() {
                    return Err("The source catalog returned no titles.".into());
                }
                Ok(out)
            })();
            let _ = tx.send(BgMsg::DiscoverLoaded(res));
        });
    }

    fn run_search(&mut self) {
        let q = self.search_query.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.next_req_id += 1;
        let id = self.next_req_id;
        self.search_req_id = id;
        self.search_loading = true;
        self.search_error = None;
        self.search_results.clear();
        self.search_scroll_y = 0;
        self.search_kb_open = false;
        self.dirty = true;

        let api = self.api.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = api.search(&q);
            let _ = tx.send(BgMsg::SearchLoaded(id, res));
        });
    }

    fn open_detail(&mut self, media: Media) {
        self.next_req_id += 1;
        let id = self.next_req_id;
        let api = self.api.clone();
        let tx = self.tx.clone();
        let m_clone = media.clone();
        self.mode = ScreenMode::Detail(DetailState {
            media,
            loading: true,
            error: None,
            season: 1,
            episodes: Vec::new(),
            ep_loading: false,
            scroll_y: 0,
            req_id: id,
        });
        self.dirty = true;
        thread::spawn(move || {
            let res = api.detail(&m_clone);
            let _ = tx.send(BgMsg::DetailLoaded(id, res));
        });
    }

    fn load_episodes(&mut self, media: Media, season: i32, req_id: u64) {
        let api = self.api.clone();
        let tx = self.tx.clone();
        thread::spawn(move || {
            let res = api.episodes(&media, season);
            let _ = tx.send(BgMsg::EpisodesLoaded(req_id, season, res));
        });
    }

    fn start_playback(&mut self, media: Media, path: String, label: String, from_start: bool) {
        self.images.clear();
        let start_secs = if from_start {
            0
        } else {
            self.store.resume_secs(&path)
        };
        let req = PlaybackRequest {
            media,
            path,
            label,
            start_secs,
        };
        let player = VideoPlayer::start(
            req,
            self.api.clone(),
            self.store.audio_boost,
            self.frame_wake.clone(),
        );
        self.mode = ScreenMode::Player(PlayerUi {
            player,
            controls_visible: true,
            controls_until: Instant::now() + Duration::from_secs(5),
            show_servers: false,
            last_seq: 0,
            last_saved_sec: 0,
            scrubbing: false,
            scrub_ms: start_secs * 1000,
            controls_drawn: true,
        });
        self.dirty = true;
    }

    fn close_player(&mut self) {
        if let ScreenMode::Player(p) = &self.mode {
            let pos = p.player.position_ms.load(Relaxed) / 1000;
            let dur = p.player.duration_ms.load(Relaxed) / 1000;
            self.store.record_progress(
                &p.player.request.media,
                &p.player.request.path,
                &p.player.request.label,
                pos,
                dur,
            );
            p.player.stop();
        }
        self.mode = ScreenMode::Tabs;
        self.dirty = true;
    }

    fn poll_bg(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                BgMsg::Consent(ok) => {
                    self.net_allowed = Some(ok);
                    if ok {
                        self.load_discover();
                    } else {
                        self.discover_loading = false;
                        self.discover_error =
                            Some("Internet permission was denied. Allow network access to browse Afterglow.".into());
                    }
                    self.dirty = true;
                }
                BgMsg::DiscoverLoaded(res) => {
                    self.discover_loading = false;
                    match res {
                        Ok(shelves) => {
                            self.shelves = shelves;
                            self.discover_error = None;
                        }
                        Err(e) => self.discover_error = Some(e),
                    }
                    self.dirty = true;
                }
                BgMsg::SearchLoaded(id, res) => {
                    if id == self.search_req_id {
                        self.search_loading = false;
                        self.search_done_query = Some(self.search_query.trim().to_string());
                        match res {
                            Ok(items) => {
                                self.search_results = items;
                                self.search_error = None;
                            }
                            Err(e) => self.search_error = Some(e),
                        }
                        self.dirty = true;
                    }
                }
                BgMsg::DetailLoaded(id, res) => {
                    let mut load_eps: Option<(Media, i32, u64)> = None;
                    if let ScreenMode::Detail(d) = &mut self.mode {
                        if d.req_id == id {
                            d.loading = false;
                            match res {
                                Ok(full) => {
                                    d.media = full.clone();
                                    d.error = None;
                                    if full.kind() == "tv" {
                                        let first_s = full
                                            .seasons
                                            .as_ref()
                                            .and_then(|s| s.first())
                                            .map(|s| s.season_number)
                                            .unwrap_or(1);
                                        d.season = first_s;
                                        d.ep_loading = true;
                                        load_eps = Some((full, first_s, id));
                                    }
                                }
                                Err(e) => d.error = Some(e),
                            }
                            self.dirty = true;
                        }
                    }
                    if let Some((m, s, rid)) = load_eps {
                        self.load_episodes(m, s, rid);
                    }
                }
                BgMsg::EpisodesLoaded(id, season, res) => {
                    if let ScreenMode::Detail(d) = &mut self.mode {
                        if d.req_id == id && d.season == season {
                            d.ep_loading = false;
                            match res {
                                Ok(eps) => {
                                    d.episodes = eps;
                                    d.error = None;
                                }
                                Err(e) => d.error = Some(e),
                            }
                            self.dirty = true;
                        }
                    }
                }
            }
        }

        if self.images.take_dirty() {
            self.dirty = true;
        }

        // Check video frame updates & periodic progress save
        let mut save_prog: Option<(Media, String, String, u32, u32)> = None;
        if let ScreenMode::Player(p) = &mut self.mode {
            let seq = p.player.state.lock().unwrap().frame_seq;
            if seq != p.last_seq {
                p.last_seq = seq;
                self.dirty = true;
            }
            if p.controls_visible
                && !p.show_servers
                && !p.scrubbing
                && !p.player.paused.load(Relaxed)
                && Instant::now() >= p.controls_until
            {
                let has_frame = p.player.state.lock().unwrap().frame.is_some();
                if has_frame {
                    p.controls_visible = false;
                    self.dirty = true;
                }
            }
            let cur_sec = p.player.position_ms.load(Relaxed) / 1000;
            if cur_sec >= p.last_saved_sec + 15 {
                p.last_saved_sec = cur_sec;
                let dur = p.player.duration_ms.load(Relaxed) / 1000;
                save_prog = Some((
                    p.player.request.media.clone(),
                    p.player.request.path.clone(),
                    p.player.request.label.clone(),
                    cur_sec,
                    dur,
                ));
            }
        }
        if let Some((m, path, label, sec, dur)) = save_prog {
            self.store.record_progress(&m, &path, &label, sec, dur);
        }
    }

    fn handle_touch(&mut self, kind: u16, x: i32, y: i32) {
        if matches!(self.mode, ScreenMode::Player(_)) {
            self.handle_player_touch(kind, x, y);
            return;
        }

        // On-screen keyboard handling (Search or Settings)
        let kb_visible = matches!(self.mode, ScreenMode::Tabs)
            && ((self.tab == Tab::Search && self.search_kb_open)
                || (self.tab == Tab::Settings && self.settings_kb_open));
        if kb_visible && y >= violet::keyboard::TOP {
            if kind == TOUCH_DOWN {
                self.keyboard.pressed = self.keyboard.key_at(x, y);
                self.dirty = true;
            } else if kind == TOUCH_UP {
                if let Some(k) = self.keyboard.pressed.take() {
                    if k == Key::Go {
                        if self.tab == Tab::Search {
                            self.run_search();
                        } else if self.tab == Tab::Settings {
                            self.apply_action(Action::SaveServiceUrl);
                        }
                    } else if self.tab == Tab::Search {
                        self.keyboard.press(k, &mut self.search_query, 60);
                    } else if self.tab == Tab::Settings {
                        self.keyboard.press(k, &mut self.settings_url_draft, 80);
                    }
                }
                self.dirty = true;
            }
            return;
        }

        match kind {
            TOUCH_DOWN => {
                self.touch_active = true;
                self.touch_start_x = x;
                self.touch_start_y = y;
                self.touch_last_x = x;
                self.touch_last_y = y;
                self.touch_moved = false;
                self.drag_horizontal = None;
                self.active_h_shelf = self.find_h_shelf_at(y);
            }
            TOUCH_MOVE if self.touch_active => {
                let dx = x - self.touch_last_x;
                let dy = y - self.touch_last_y;
                let total_dx = (x - self.touch_start_x).abs();
                let total_dy = (y - self.touch_start_y).abs();
                if total_dx > 16 || total_dy > 16 {
                    self.touch_moved = true;
                    if self.drag_horizontal.is_none() {
                        self.drag_horizontal = Some(total_dx > total_dy && self.active_h_shelf.is_some());
                    }
                }
                if self.drag_horizontal == Some(true) {
                    if let Some(idx) = self.active_h_shelf {
                        if idx == usize::MAX {
                            self.continue_scroll_x = (self.continue_scroll_x - dx).max(0);
                        } else if let Some(sh) = self.shelves.get_mut(idx) {
                            let max_x = ((sh.items.len() as i32) * 234 - 640).max(0);
                            sh.scroll_x = (sh.scroll_x - dx).clamp(0, max_x);
                        }
                        self.dirty = true;
                    }
                } else if self.touch_moved {
                    match &mut self.mode {
                        ScreenMode::Tabs => match self.tab {
                            Tab::Discover => {
                                self.discover_scroll_y = (self.discover_scroll_y - dy).clamp(0, 3200);
                            }
                            Tab::Search => {
                                self.search_scroll_y = (self.search_scroll_y - dy).clamp(0, 3200);
                            }
                            Tab::MyList => {
                                self.mylist_scroll_y = (self.mylist_scroll_y - dy).clamp(0, 2400);
                            }
                            Tab::Settings => {
                                self.settings_scroll_y = (self.settings_scroll_y - dy).clamp(0, 800);
                            }
                        },
                        ScreenMode::Detail(d) => {
                            d.scroll_y = (d.scroll_y - dy).clamp(0, 5000);
                        }
                        ScreenMode::Player(_) => {}
                    }
                    self.dirty = true;
                }
                self.touch_last_x = x;
                self.touch_last_y = y;
            }
            TOUCH_UP if self.touch_active => {
                self.touch_active = false;
                if !self.touch_moved {
                    self.handle_tap(x, y);
                }
            }
            _ => {}
        }
    }

    fn find_h_shelf_at(&self, y: i32) -> Option<usize> {
        if !matches!(self.mode, ScreenMode::Tabs) || self.tab != Tab::Discover {
            return None;
        }
        let mut cy = BODY_TOP - self.discover_scroll_y;
        if self.shelves.first().and_then(|s| s.items.first()).is_some() {
            cy += 580;
        }
        if !self.store.history.is_empty() {
            if y >= cy && y <= cy + 280 {
                return Some(usize::MAX);
            }
            cy += 296;
        }
        for i in 0..self.shelves.len() {
            if y >= cy && y <= cy + 410 {
                return Some(i);
            }
            cy += 426;
        }
        None
    }

    fn handle_tap(&mut self, x: i32, y: i32) {
        // Left header ear: ‹ Home or ‹ Back
        let left_ear = Rect::new(16, SAFE_TOP - 2, 200, HEADER_BOT + 4);
        if left_ear.contains(x, y) {
            match self.mode {
                ScreenMode::Tabs => violet::home(),
                ScreenMode::Detail(_) => {
                    self.mode = ScreenMode::Tabs;
                    self.dirty = true;
                }
                ScreenMode::Player(_) => self.close_player(),
            }
            return;
        }

        // Bottom tab bar when in Tabs mode (and keyboard not covering it)
        let kb_visible = matches!(self.mode, ScreenMode::Tabs)
            && ((self.tab == Tab::Search && self.search_kb_open)
                || (self.tab == Tab::Settings && self.settings_kb_open));
        if matches!(self.mode, ScreenMode::Tabs) && !kb_visible && y >= TAB_TOP {
            let idx = ((x - 20).max(0) * 4 / (W as i32 - 40)).clamp(0, 3);
            let new_tab = match idx {
                0 => Tab::Discover,
                1 => Tab::Search,
                2 => Tab::MyList,
                _ => Tab::Settings,
            };
            if new_tab != self.tab {
                self.tab = new_tab;
                self.settings_kb_open = false;
                if new_tab == Tab::Search && self.search_results.is_empty() {
                    self.search_kb_open = true;
                }
                self.dirty = true;
            }
            return;
        }

        // Check registered hit targets (last drawn wins)
        let action = self
            .hits
            .iter()
            .rev()
            .find(|h| h.rect.contains(x, y))
            .map(|h| h.action.clone());
        if let Some(act) = action {
            self.apply_action(act);
        } else if self.tab == Tab::Search && self.search_kb_open && y < violet::keyboard::TOP {
            self.search_kb_open = false;
            self.dirty = true;
        } else if self.tab == Tab::Settings && self.settings_kb_open && y < violet::keyboard::TOP {
            self.settings_kb_open = false;
            self.dirty = true;
        }
    }

    fn handle_player_touch(&mut self, kind: u16, x: i32, y: i32) {
        let mut chosen_srv: Option<usize> = None;
        let mut close_srv = false;
        let mut do_close_player = false;

        if let ScreenMode::Player(p) = &mut self.mode {
            // Smooth draggable scrub bar (TOUCH_DOWN -> TOUCH_MOVE -> TOUCH_UP)
            if p.scrubbing {
                let dur = p.player.duration_ms.load(Relaxed);
                let frac = ((x - 44) as f64 / (676 - 44) as f64).clamp(0.0, 1.0);
                p.scrub_ms = (dur as f64 * frac) as u32;
                p.controls_until = Instant::now() + Duration::from_secs(5);
                if kind == TOUCH_UP {
                    p.scrubbing = false;
                    if dur > 0 {
                        p.player.seek_to(p.scrub_ms);
                    }
                }
                self.dirty = true;
                return;
            }

            if kind != TOUCH_DOWN {
                return;
            }

            if p.show_servers {
                let st = p.player.state.lock().unwrap();
                for (i, _) in st.servers.iter().enumerate() {
                    let r = Rect::new(80, 260 + i as i32 * 96, 640, 344 + i as i32 * 96);
                    if r.contains(x, y) {
                        chosen_srv = Some(i);
                        break;
                    }
                }
                close_srv = true;
            } else if !p.controls_visible {
                p.controls_visible = true;
                p.controls_until = Instant::now() + Duration::from_secs(5);
                self.dirty = true;
                return;
            } else {
                // Top bar buttons
                if Rect::new(16, SAFE_TOP - 2, 200, HEADER_BOT + 6).contains(x, y) {
                    do_close_player = true;
                } else if Rect::new(428, SAFE_TOP, 560, HEADER_BOT).contains(x, y) {
                    p.show_servers = true;
                    p.controls_until = Instant::now() + Duration::from_secs(15);
                    self.dirty = true;
                    return;
                } else if Rect::new(568, SAFE_TOP, 696, HEADER_BOT).contains(x, y) {
                    self.store.landscape_player = !self.store.landscape_player;
                    self.store.save();
                    p.controls_drawn = true; // force full redraw for orientation switch
                    p.controls_until = Instant::now() + Duration::from_secs(5);
                    self.dirty = true;
                    return;
                } else if Rect::new(24, 1210, 140, 1306).contains(x, y) {
                    p.player.seek_by(-60_000);
                    p.controls_until = Instant::now() + Duration::from_secs(5);
                    self.dirty = true;
                    return;
                } else if Rect::new(150, 1210, 266, 1306).contains(x, y) {
                    p.player.seek_by(-15_000);
                    p.controls_until = Instant::now() + Duration::from_secs(5);
                    self.dirty = true;
                    return;
                } else if Rect::new(278, 1200, 442, 1314).contains(x, y) {
                    p.player.toggle_pause();
                    p.controls_until = Instant::now() + Duration::from_secs(5);
                    self.dirty = true;
                    return;
                } else if Rect::new(454, 1210, 570, 1306).contains(x, y) {
                    p.player.seek_by(15_000);
                    p.controls_until = Instant::now() + Duration::from_secs(5);
                    self.dirty = true;
                    return;
                } else if Rect::new(580, 1210, 696, 1306).contains(x, y) {
                    p.player.seek_by(60_000);
                    p.controls_until = Instant::now() + Duration::from_secs(5);
                    self.dirty = true;
                    return;
                } else if Rect::new(20, 1400, 700, 1545).contains(x, y) {
                    let dur = p.player.duration_ms.load(Relaxed);
                    if dur > 0 {
                        let frac = ((x - 44) as f64 / (676 - 44) as f64).clamp(0.0, 1.0);
                        p.scrubbing = true;
                        p.scrub_ms = (dur as f64 * frac) as u32;
                    }
                    p.controls_until = Instant::now() + Duration::from_secs(5);
                    self.dirty = true;
                    return;
                } else {
                    p.controls_visible = false;
                    self.dirty = true;
                    return;
                }
            }
        }

        if do_close_player {
            self.close_player();
            return;
        }
        if let Some(i) = chosen_srv {
            self.apply_action(Action::SwitchServer(i));
        }
        if close_srv {
            if let ScreenMode::Player(p) = &mut self.mode {
                p.show_servers = false;
                p.controls_until = Instant::now() + Duration::from_secs(5);
            }
            self.dirty = true;
        }
    }

    fn apply_action(&mut self, action: Action) {
        match action {
            Action::OpenMedia(m) => self.open_detail(m),
            Action::PlayMovie(m, path, from_start) => {
                self.start_playback(m, path, "Movie".into(), from_start);
            }
            Action::PlayEpisode(m, path, label) => {
                self.start_playback(m, path, label, false);
            }
            Action::ToggleSave(m) => {
                self.store.toggle_saved(&m);
                self.dirty = true;
            }
            Action::SelectSeason(s) => {
                let mut load: Option<(Media, i32, u64)> = None;
                if let ScreenMode::Detail(d) = &mut self.mode {
                    if d.season != s {
                        d.season = s;
                        d.episodes.clear();
                        d.ep_loading = true;
                        d.error = None;
                        load = Some((d.media.clone(), s, d.req_id));
                    }
                }
                if let Some((m, sn, rid)) = load {
                    self.load_episodes(m, sn, rid);
                }
                self.dirty = true;
            }
            Action::RemoveHistory(path) => {
                self.store.remove_history(&path);
                self.dirty = true;
            }
            Action::RetryDiscover => {
                if self.net_allowed == Some(false) {
                    self.request_consent();
                } else {
                    self.load_discover();
                }
            }
            Action::RetrySearch => self.run_search(),
            Action::RetryDetail => {
                if let ScreenMode::Detail(d) = &self.mode {
                    let m = d.media.clone();
                    self.open_detail(m);
                }
            }
            Action::FocusSearchInput => {
                self.search_kb_open = true;
                self.dirty = true;
            }
            Action::NewSearch => {
                self.search_query.clear();
                self.search_results.clear();
                self.search_done_query = None;
                self.search_error = None;
                self.search_kb_open = true;
                self.dirty = true;
            }
            Action::EditServiceUrl => {
                self.settings_kb_open = true;
                self.dirty = true;
            }
            Action::SaveServiceUrl => {
                let u = self.settings_url_draft.trim().trim_end_matches('/').to_string();
                if u.starts_with("https://") && u.len() > 10 {
                    self.store.service_url = u.clone();
                    self.store.save();
                    self.api = BingeAPI::new(&u);
                    self.settings_kb_open = false;
                    self.settings_status = Some("Connection saved.".into());
                    self.load_discover();
                } else {
                    self.settings_status = Some("Enter an HTTPS address (e.g. https://bingebang.sx)".into());
                }
                self.dirty = true;
            }
            Action::ToggleLandscape => {
                self.store.landscape_player = !self.store.landscape_player;
                self.store.save();
                self.dirty = true;
            }
            Action::ToggleAudioBoost => {
                self.store.audio_boost = !self.store.audio_boost;
                self.store.save();
                self.dirty = true;
            }
            Action::SwitchServer(idx) => {
                if let ScreenMode::Player(p) = &self.mode {
                    p.player.select_server(idx);
                }
                self.dirty = true;
            }
        }
    }

    fn draw(&mut self, c: &mut Canvas, fonts: &Fonts) -> Option<Rect> {
        self.hits.clear();
        c.set_clip(c.bounds());

        if matches!(self.mode, ScreenMode::Player(_)) {
            return self.draw_player(c, fonts);
        }

        let bg = match (&self.mode, self.tab) {
            (ScreenMode::Detail(_), _) | (ScreenMode::Tabs, Tab::Discover) => BG_BLACK,
            _ => BG_OBSIDIAN,
        };
        c.fill(c.bounds(), bg);

        let kb_visible = matches!(self.mode, ScreenMode::Tabs)
            && ((self.tab == Tab::Search && self.search_kb_open)
                || (self.tab == Tab::Settings && self.settings_kb_open));
        let body_bot = if kb_visible {
            violet::keyboard::TOP - 8
        } else if matches!(self.mode, ScreenMode::Tabs) {
            BODY_BOT
        } else {
            H as i32
        };

        c.set_clip(Rect::new(0, BODY_TOP, W as i32, body_bot));
        match &self.mode {
            ScreenMode::Tabs => match self.tab {
                Tab::Discover => self.draw_discover(c, fonts),
                Tab::Search => self.draw_search(c, fonts),
                Tab::MyList => self.draw_mylist(c, fonts),
                Tab::Settings => self.draw_settings(c, fonts),
            },
            ScreenMode::Detail(_) => self.draw_detail(c, fonts),
            ScreenMode::Player(_) => {}
        }

        c.set_clip(c.bounds());
        self.draw_top_bar(c, fonts);
        if kb_visible {
            self.keyboard.draw(c, fonts);
        } else if matches!(self.mode, ScreenMode::Tabs) {
            self.draw_tab_bar(c, fonts);
        }
        None
    }

    fn draw_top_bar(&self, c: &mut Canvas, fonts: &Fonts) {
        // Solid obsidian strip below trusted 72 px notch bar
        c.fill(Rect::new(0, 72, W as i32, BODY_TOP), BG_BLACK);
        let left_label = match self.mode {
            ScreenMode::Tabs => "‹ Home",
            _ => "‹ Back",
        };
        outline_pill(
            c,
            &fonts.medium(24.0),
            Rect::new(24, SAFE_TOP, 188, HEADER_BOT),
            left_label,
            SURFACE,
            BORDER,
            INK,
        );

        // Right header: Afterglow amber cinema mark + wordmark (optically centered in y = 80..146)
        let hdr_r = Rect::new(430, SAFE_TOP, 696, HEADER_BOT);
        let cy = (SAFE_TOP + HEADER_BOT) as f32 * 0.5;
        let word_face = fonts.bold(24.0);
        c.circle(464.0, cy, 14.0, AMBER);
        c.circle(464.0, cy, 10.0, BG_BLACK);
        draw_play_icon(c, 464.5, cy, 5.5, AMBER);
        word_face.draw(c, "AFTERGLOW", 488, center_baseline(&word_face, hdr_r), AMBER);
    }

    fn draw_tab_bar(&self, c: &mut Canvas, fonts: &Fonts) {
        c.fill(Rect::new(0, TAB_TOP - 8, W as i32, H as i32), BG_BLACK);
        let pill = Rect::new(20, TAB_TOP, W as i32 - 20, 1580);
        panel(c, pill, 46.0, SURFACE, BORDER);

        let tabs = [
            (Tab::Discover, "Discover"),
            (Tab::Search, "Search"),
            (Tab::MyList, "My List"),
            (Tab::Settings, "Settings"),
        ];
        let seg_w = pill.width() / 4;
        let face = fonts.bold(24.0);
        for (i, (t, label)) in tabs.iter().enumerate() {
            let x0 = pill.x0 + i as i32 * seg_w + 6;
            let x1 = if i == 3 {
                pill.x1 - 6
            } else {
                pill.x0 + (i as i32 + 1) * seg_w - 6
            };
            let r = Rect::new(x0, pill.y0 + 6, x1, pill.y1 - 6);
            if *t == self.tab {
                pill_button(c, &face, r, label, INK, BG_BLACK);
            } else {
                let base = center_baseline(&face, r);
                face.centered(c, label, r.x0, r.x1, base, INK_DIM);
            }
        }
    }

    fn draw_discover(&mut self, c: &mut Canvas, fonts: &Fonts) {
        let mut y = BODY_TOP - self.discover_scroll_y;

        if self.discover_loading && self.shelves.is_empty() {
            fonts
                .bold(30.0)
                .centered(c, "Loading your cinema…", 0, W as i32, 680, INK);
            fonts
                .regular(22.0)
                .centered(c, &self.store.service_url, 0, W as i32, 725, MUTED);
            return;
        }

        if let Some(ref err) = self.discover_error {
            if self.shelves.is_empty() {
                fonts
                    .bold(34.0)
                    .centered(c, "Connection interrupted", 40, W as i32 - 40, 620, INK);
                let lines = wrap_lines(&fonts.regular(24.0), err, 620, 4);
                for (i, l) in lines.iter().enumerate() {
                    fonts
                        .regular(24.0)
                        .centered(c, l, 40, W as i32 - 40, 676 + i as i32 * 34, MUTED);
                }
                let btn = Rect::new(220, 820, 500, 900);
                pill_button(c, &fonts.bold(26.0), btn, "Try again", AMBER, BG_BLACK);
                self.hits.push(HitAction {
                    rect: btn,
                    action: Action::RetryDiscover,
                });
                return;
            }
        }

        // 1. Spotlight Hero
        if let Some(hero) = self.shelves.first().and_then(|s| s.items.first()).cloned() {
            let hero_r = Rect::new(0, y, W as i32, y + 560);
            if hero_r.y1 > BODY_TOP && hero_r.y0 < BODY_BOT {
                if let Some(url) = hero.backdrop_url() {
                    if let Some(img) = self.images.get(&url) {
                        blit_cover(c, &img, hero_r, Rect::new(0, BODY_TOP, W as i32, BODY_BOT));
                    } else {
                        c.fill(hero_r, SURFACE);
                    }
                } else {
                    c.fill(hero_r, SURFACE);
                }
                darken_gradient(c, hero_r, 0.20, 0.96);

                let tx = 32;
                let mut ty = y + 245;
                fonts.bold(18.0).draw(c, "AFTERGLOW", tx, ty, AMBER);
                c.fill(Rect::new(tx + 132, ty - 16, tx + 134, ty + 2), BORDER);
                fonts.medium(18.0).draw(c, "IN THE SPOTLIGHT", tx + 148, ty, INK_DIM);
                ty += 48;

                let title_lines = wrap_lines(&fonts.bold(42.0), hero.display_title(), 650, 2);
                for l in &title_lines {
                    fonts.bold(42.0).draw(c, l, tx, ty, INK);
                    ty += 50;
                }
                let meta = hero.metadata_line();
                if !meta.is_empty() {
                    fonts.medium(20.0).draw(c, &meta, tx, ty, INK_DIM);
                    ty += 34;
                }
                if let Some(ref ov) = hero.overview {
                    let ov_lines = wrap_lines(&fonts.regular(21.0), ov, 650, 2);
                    for l in &ov_lines {
                        fonts.regular(21.0).draw(c, l, tx, ty, MUTED);
                        ty += 28;
                    }
                }
                let cta = Rect::new(tx, (y + 474).max(ty + 8), tx + 248, (y + 536).max(ty + 70));
                pill_button_with_play(c, &fonts.bold(24.0), cta, "Explore title", INK, BG_BLACK);
                self.hits.push(HitAction {
                    rect: cta,
                    action: Action::OpenMedia(hero.clone()),
                });
                self.hits.push(HitAction {
                    rect: hero_r,
                    action: Action::OpenMedia(hero),
                });
            }
            y += 580;
        }

        // 2. Continue watching shelf
        if !self.store.history.is_empty() {
            if y + 290 > BODY_TOP && y < BODY_BOT {
                fonts.bold(30.0).draw(c, "Continue watching", 28, y + 34, INK);
                let mut cx = 28 - self.continue_scroll_x;
                for entry in self.store.history.clone() {
                    let card_r = Rect::new(cx, y + 54, cx + 320, y + 234);
                    if card_r.x1 > 0 && card_r.x0 < W as i32 {
                        let m = entry.item.to_media();
                        if let Some(url) = m.backdrop_url() {
                            if let Some(img) = self.images.get(&url) {
                                blit_cover(c, &img, card_r, Rect::new(0, BODY_TOP, W as i32, BODY_BOT));
                            } else {
                                c.fill(card_r, SURFACE);
                            }
                        } else {
                            c.fill(card_r, SURFACE);
                        }
                        darken_gradient(c, Rect::new(card_r.x0, card_r.y0 + 90, card_r.x1, card_r.y1), 0.0, 0.85);
                        draw_play_icon(c, (card_r.x0 + 26) as f32, (card_r.y1 - 28) as f32, 9.0, INK);
                        // Amber progress bar
                        c.fill(Rect::new(card_r.x0, card_r.y1 - 6, card_r.x1, card_r.y1), BORDER);
                        let frac = if entry.duration > 0 {
                            (entry.seconds as f32 / entry.duration as f32).clamp(0.02, 1.0)
                        } else {
                            0.25
                        };
                        let pw = (card_r.width() as f32 * frac) as i32;
                        c.fill(Rect::new(card_r.x0, card_r.y1 - 6, card_r.x0 + pw, card_r.y1), AMBER);

                        let title = truncate(&fonts.medium(22.0), &entry.item.title, 316);
                        fonts.medium(22.0).draw(c, &title, cx, y + 266, INK);
                        self.hits.push(HitAction {
                            rect: Rect::new(cx, y + 54, cx + 320, y + 280),
                            action: Action::OpenMedia(m),
                        });
                    }
                    cx += 340;
                }
            }
            y += 296;
        }

        // 3. Catalog shelves (Trending movies, Trending series, Popular movies, Top-rated series)
        let shelves_len = self.shelves.len();
        for idx in 0..shelves_len {
            let shelf = self.shelves[idx].clone();
            if y + 420 > BODY_TOP && y < BODY_BOT {
                fonts.bold(30.0).draw(c, &shelf.title, 28, y + 36, INK);
                let count_txt = format!("{} TITLES", shelf.items.len());
                let cw = fonts.medium(16.0).width(&count_txt);
                fonts
                    .medium(16.0)
                    .draw(c, &count_txt, W as i32 - 28 - cw, y + 34, MUTED);

                let mut cx = 28 - shelf.scroll_x;
                for item in &shelf.items {
                    let pr = Rect::new(cx, y + 56, cx + 210, y + 370);
                    if pr.x1 > 0 && pr.x0 < W as i32 {
                        self.draw_poster_card(c, fonts, item, pr);
                    }
                    cx += 230;
                }
            }
            y += 426;
        }
    }

    fn draw_poster_card(&mut self, c: &mut Canvas, fonts: &Fonts, media: &Media, r: Rect) {
        let img_r = Rect::new(r.x0, r.y0, r.x1, r.y0 + (r.width() * 3 / 2));
        c.fill(img_r, SURFACE);
        if let Some(url) = media.poster_url() {
            if let Some(img) = self.images.get(&url) {
                blit_cover(c, &img, img_r, Rect::new(0, BODY_TOP, W as i32, BODY_BOT));
            }
        }
        // Subtle hairline border
        c.fill(Rect::new(img_r.x0, img_r.y0, img_r.x1, img_r.y0 + 1), BORDER);
        c.fill(Rect::new(img_r.x0, img_r.y1 - 1, img_r.x1, img_r.y1), BORDER);
        c.fill(Rect::new(img_r.x0, img_r.y0, img_r.x0 + 1, img_r.y1), BORDER);
        c.fill(Rect::new(img_r.x1 - 1, img_r.y0, img_r.x1, img_r.y1), BORDER);

        let t = truncate(&fonts.medium(21.0), media.display_title(), r.width());
        fonts.medium(21.0).draw(c, &t, r.x0, img_r.y1 + 28, INK);
        self.hits.push(HitAction {
            rect: Rect::new(r.x0, r.y0, r.x1, img_r.y1 + 42),
            action: Action::OpenMedia(media.clone()),
        });
    }

    fn draw_search(&mut self, c: &mut Canvas, fonts: &Fonts) {
        let mut y = BODY_TOP + 16 - self.search_scroll_y;
        fonts.bold(16.0).draw(c, "FIND YOUR NEXT FAVORITE", 28, y + 18, AMBER);
        fonts.bold(44.0).draw(c, "Search", 28, y + 66, INK);
        fonts
            .regular(22.0)
            .draw(c, "Movies, series, and something worth staying in for.", 28, y + 100, MUTED);

        // Search input box + New button
        let box_r = Rect::new(28, y + 122, 540, y + 190);
        let new_r = Rect::new(554, y + 122, 692, y + 190);
        panel(
            c,
            box_r,
            34.0,
            if self.search_kb_open { INK } else { SURFACE_HI },
            if self.search_kb_open { AMBER } else { BORDER },
        );
        let q_text = if self.search_query.is_empty() {
            "Movies and series…"
        } else {
            self.search_query.as_str()
        };
        let q_ink = if self.search_kb_open {
            if self.search_query.is_empty() { MUTED } else { BG_BLACK }
        } else if self.search_query.is_empty() {
            MUTED
        } else {
            INK
        };
        let q_face = fonts.medium(26.0);
        let shown = truncate(&q_face, q_text, box_r.width() - 40);
        q_face.draw(c, &shown, box_r.x0 + 22, center_baseline(&q_face, box_r), q_ink);
        self.hits.push(HitAction {
            rect: box_r,
            action: Action::FocusSearchInput,
        });

        outline_pill(c, &fonts.bold(22.0), new_r, "New", AMBER_DARK, AMBER, AMBER);
        self.hits.push(HitAction {
            rect: new_r,
            action: Action::NewSearch,
        });

        y += 220;
        let q = self.search_query.trim().to_string();
        if q.is_empty() {
            fonts.bold(28.0).draw(c, "What are you in the mood for?", 28, y + 50, INK);
            fonts
                .regular(22.0)
                .draw(c, "Tap the search bar and press Go to search.", 28, y + 86, MUTED);
            return;
        }
        if self.search_loading {
            fonts
                .medium(26.0)
                .draw(c, &format!("Searching for “{q}”…"), 28, y + 50, AMBER);
            return;
        }
        if let Some(ref err) = self.search_error {
            fonts.bold(28.0).draw(c, "Search couldn't connect", 28, y + 48, INK);
            fonts.regular(22.0).draw(c, &truncate(&fonts.regular(22.0), err, 660), 28, y + 82, MUTED);
            let btn = Rect::new(28, y + 108, 220, y + 170);
            pill_button(c, &fonts.bold(22.0), btn, "Try again", AMBER, BG_BLACK);
            self.hits.push(HitAction {
                rect: btn,
                action: Action::RetrySearch,
            });
            return;
        }
        if self.search_done_query.is_some() && self.search_results.is_empty() {
            fonts.bold(28.0).draw(c, "No titles found", 28, y + 48, INK);
            fonts
                .regular(22.0)
                .draw(c, "Try another title or check the spelling.", 28, y + 82, MUTED);
            return;
        }
        if !self.search_results.is_empty() {
            let hdr = format!("Results ({})", self.search_results.len());
            fonts.bold(26.0).draw(c, &hdr, 28, y + 26, INK);
            y += 48;
            let results = self.search_results.clone();
            let col_w = 208;
            let gap = 20;
            for (i, item) in results.iter().enumerate() {
                let col = (i % 3) as i32;
                let row = (i / 3) as i32;
                let rx = 28 + col * (col_w + gap);
                let ry = y + row * 366;
                if ry + 360 > BODY_TOP && ry < BODY_BOT {
                    self.draw_poster_card(c, fonts, item, Rect::new(rx, ry, rx + col_w, ry + 356));
                }
            }
        }
    }

    fn draw_mylist(&mut self, c: &mut Canvas, fonts: &Fonts) {
        let mut y = BODY_TOP + 16 - self.mylist_scroll_y;
        fonts.bold(16.0).draw(c, "YOUR COLLECTION", 28, y + 18, AMBER);
        fonts.bold(44.0).draw(c, "My List", 28, y + 66, INK);
        fonts
            .regular(22.0)
            .draw(c, "The ones you saved. The stories you're still in.", 28, y + 100, MUTED);
        y += 136;

        if !self.store.history.is_empty() {
            fonts
                .bold(28.0)
                .draw(c, &format!("Continue watching  ({})", self.store.history.len()), 28, y + 28, INK);
            y += 48;
            for entry in self.store.history.clone() {
                let row_r = Rect::new(28, y, 692, y + 124);
                if row_r.y1 > BODY_TOP && row_r.y0 < BODY_BOT {
                    panel(c, row_r, 18.0, SURFACE, BORDER);
                    let m = entry.item.to_media();
                    let thumb = Rect::new(row_r.x0 + 12, row_r.y0 + 12, row_r.x0 + 182, row_r.y1 - 12);
                    if let Some(url) = m.backdrop_url() {
                        if let Some(img) = self.images.get(&url) {
                            blit_cover(c, &img, thumb, Rect::new(0, BODY_TOP, W as i32, BODY_BOT));
                        } else {
                            c.fill(thumb, SURFACE_HI);
                        }
                    } else {
                        c.fill(thumb, SURFACE_HI);
                    }
                    let title = truncate(&fonts.bold(24.0), &entry.item.title, 340);
                    fonts.bold(24.0).draw(c, &title, thumb.x1 + 18, row_r.y0 + 46, INK);
                    let sub = format!("{}  ·  {}", entry.label, format_time(entry.seconds));
                    fonts.regular(20.0).draw(c, &sub, thumb.x1 + 18, row_r.y0 + 78, MUTED);

                    let rem_r = Rect::new(row_r.x1 - 128, row_r.y0 + 34, row_r.x1 - 14, row_r.y0 + 90);
                    outline_pill(c, &fonts.medium(20.0), rem_r, "Remove", SURFACE_HI, BORDER, INK_DIM);
                    self.hits.push(HitAction {
                        rect: Rect::new(row_r.x0, row_r.y0, rem_r.x0 - 8, row_r.y1),
                        action: Action::OpenMedia(m),
                    });
                    self.hits.push(HitAction {
                        rect: rem_r,
                        action: Action::RemoveHistory(entry.path),
                    });
                }
                y += 138;
            }
            y += 20;
        }

        if self.store.saved.is_empty() {
            let empty_r = Rect::new(28, y, 692, y + 186);
            panel(c, empty_r, 24.0, SURFACE, BORDER);
            fonts.bold(26.0).draw(c, "A good story is worth saving.", 56, y + 54, INK);
            let lines = wrap_lines(
                &fonts.regular(21.0),
                "Explore Discover or Search, then choose Save to My List on any title.",
                608,
                2,
            );
            for (i, l) in lines.iter().enumerate() {
                fonts.regular(21.0).draw(c, l, 56, y + 92 + i as i32 * 30, MUTED);
            }
            fonts
                .regular(18.0)
                .draw(c, "Your collection stays on this Violet phone.", 56, y + 160, MUTED);
        } else {
            fonts
                .bold(28.0)
                .draw(c, &format!("Saved for later  ({})", self.store.saved.len()), 28, y + 28, INK);
            y += 50;
            let saved = self.store.saved.clone();
            let col_w = 208;
            let gap = 20;
            for (i, item) in saved.iter().enumerate() {
                let col = (i % 3) as i32;
                let row = (i / 3) as i32;
                let rx = 28 + col * (col_w + gap);
                let ry = y + row * 366;
                if ry + 360 > BODY_TOP && ry < BODY_BOT {
                    self.draw_poster_card(c, fonts, &item.to_media(), Rect::new(rx, ry, rx + col_w, ry + 356));
                }
            }
        }
    }

    fn draw_settings(&mut self, c: &mut Canvas, fonts: &Fonts) {
        let mut y = BODY_TOP + 16 - self.settings_scroll_y;
        fonts.bold(16.0).draw(c, "YOUR AFTERGLOW", 28, y + 18, AMBER);
        fonts.bold(44.0).draw(c, "Settings", 28, y + 66, INK);
        fonts
            .regular(22.0)
            .draw(c, "Make Afterglow feel right for you.", 28, y + 100, MUTED);
        y += 130;

        // Card 1: Connection
        let c1 = Rect::new(28, y, 692, y + 260);
        panel(c, c1, 24.0, SURFACE, BORDER);
        fonts.bold(28.0).draw(c, "Connection", 54, y + 48, INK);
        fonts
            .regular(21.0)
            .draw(c, "Where your catalogue and streams come from.", 54, y + 82, MUTED);
        let url_r = Rect::new(54, y + 102, 666, y + 164);
        panel(
            c,
            url_r,
            16.0,
            if self.settings_kb_open { INK } else { BG_OBSIDIAN },
            if self.settings_kb_open { AMBER } else { BORDER },
        );
        let url_face = fonts.medium(23.0);
        let shown = truncate(&url_face, &self.settings_url_draft, url_r.width() - 32);
        url_face.draw(
            c,
            &shown,
            url_r.x0 + 18,
            center_baseline(&url_face, url_r),
            if self.settings_kb_open { BG_BLACK } else { INK },
        );
        self.hits.push(HitAction {
            rect: url_r,
            action: Action::EditServiceUrl,
        });

        let save_r = Rect::new(54, y + 180, 260, y + 236);
        outline_pill(c, &fonts.bold(22.0), save_r, "Save address", AMBER_DARK, AMBER, AMBER);
        self.hits.push(HitAction {
            rect: save_r,
            action: Action::SaveServiceUrl,
        });
        if let Some(ref st) = self.settings_status {
            fonts
                .medium(19.0)
                .draw(c, &truncate(&fonts.medium(19.0), st, 380), 278, y + 215, AMBER);
        }
        y += 282;

        // Card 2: Playback & Audio
        let c2 = Rect::new(28, y, 692, y + 276);
        panel(c, c2, 24.0, SURFACE, BORDER);
        fonts.bold(28.0).draw(c, "Playback & Audio", 54, y + 48, INK);

        let land_r = Rect::new(54, y + 72, 666, y + 148);
        panel(
            c,
            land_r,
            18.0,
            if self.store.landscape_player { AMBER_DARK } else { SURFACE_HI },
            if self.store.landscape_player { AMBER } else { BORDER },
        );
        let tog_face = fonts.bold(23.0);
        tog_face.draw(c, "Landscape cinema mode", 76, center_baseline(&tog_face, land_r), INK);
        let lv = if self.store.landscape_player { "On" } else { "Off" };
        let lvw = tog_face.width(lv);
        tog_face.draw(c, lv, land_r.x1 - 24 - lvw, center_baseline(&tog_face, land_r), AMBER);
        self.hits.push(HitAction {
            rect: land_r,
            action: Action::ToggleLandscape,
        });

        let aud_r = Rect::new(54, y + 166, 666, y + 242);
        panel(
            c,
            aud_r,
            18.0,
            if self.store.audio_boost { AMBER_DARK } else { SURFACE_HI },
            if self.store.audio_boost { AMBER } else { BORDER },
        );
        tog_face.draw(c, "Movie audio processing", 76, center_baseline(&tog_face, aud_r), INK);
        let av = if self.store.audio_boost { "On" } else { "Off" };
        let avw = tog_face.width(av);
        tog_face.draw(c, av, aud_r.x1 - 24 - avw, center_baseline(&tog_face, aud_r), AMBER);
        self.hits.push(HitAction {
            rect: aud_r,
            action: Action::ToggleAudioBoost,
        });
        y += 298;

        // Card 3: About Afterglow
        let c3 = Rect::new(28, y, 692, y + 190);
        panel(c, c3, 24.0, SURFACE, BORDER);
        fonts.bold(28.0).draw(c, "About Afterglow", 54, y + 48, INK);
        fonts.medium(22.0).draw(c, "Afterglow for VioletOS  ·  Standalone", 54, y + 86, INK_DIM);
        fonts
            .regular(20.0)
            .draw(c, "Your list and watch progress stay on this phone.", 54, y + 122, MUTED);
        fonts
            .regular(19.0)
            .draw(c, "On-device H.264 + AAC HLS playback via Wi-Fi.", 54, y + 154, MUTED);
    }

    fn draw_detail(&mut self, c: &mut Canvas, fonts: &Fonts) {
        let ScreenMode::Detail(d) = &self.mode else { return };
        let media = d.media.clone();
        let scroll_y = d.scroll_y;
        let loading = d.loading;
        let error = d.error.clone();
        let season = d.season;
        let episodes = d.episodes.clone();
        let ep_loading = d.ep_loading;

        let mut y = BODY_TOP - scroll_y;

        // Full-bleed hero backdrop
        let hero_r = Rect::new(0, y, W as i32, y + 460);
        if hero_r.y1 > BODY_TOP && hero_r.y0 < H as i32 {
            if let Some(url) = media.backdrop_url() {
                if let Some(img) = self.images.get(&url) {
                    blit_cover(c, &img, hero_r, Rect::new(0, BODY_TOP, W as i32, H as i32));
                } else {
                    c.fill(hero_r, SURFACE);
                }
            } else {
                c.fill(hero_r, SURFACE);
            }
            darken_gradient(c, hero_r, 0.25, 1.0);
        }

        let mut ty = y + 290;
        let title_lines = wrap_lines(&fonts.bold(42.0), media.display_title(), 660, 2);
        for l in &title_lines {
            fonts.bold(42.0).draw(c, l, 28, ty, INK);
            ty += 50;
        }
        let meta = media.metadata_line();
        if !meta.is_empty() {
            fonts.medium(21.0).draw(c, &meta, 28, ty, INK_DIM);
            ty += 34;
        }

        // Action buttons
        y = ty.max(y + 420) + 16;
        if media.kind() == "movie" {
            if let Some(path) = media.play_url.clone() {
                let res_secs = self.store.resume_secs(&path);
                let label = if res_secs > 0 {
                    format!("Resume ({})", format_time(res_secs))
                } else {
                    "Play movie".to_string()
                };
                let play_r = Rect::new(28, y, if res_secs > 0 { 420 } else { 692 }, y + 76);
                pill_button_with_play(c, &fonts.bold(26.0), play_r, &label, AMBER, BG_BLACK);
                self.hits.push(HitAction {
                    rect: play_r,
                    action: Action::PlayMovie(media.clone(), path.clone(), false),
                });

                if res_secs > 0 {
                    let over_r = Rect::new(436, y, 692, y + 76);
                    outline_pill(c, &fonts.bold(23.0), over_r, "Start over", SURFACE, BORDER, INK);
                    self.hits.push(HitAction {
                        rect: over_r,
                        action: Action::PlayMovie(media.clone(), path, true),
                    });
                }
                y += 94;
            }
        }

        let saved = self.store.contains(&media);
        let save_r = Rect::new(28, y, 360, y + 68);
        outline_pill_with_icon(
            c,
            &fonts.medium(23.0),
            save_r,
            if saved { "Saved to My List" } else { "Save to My List" },
            saved,
            if saved { AMBER_DARK } else { SURFACE },
            if saved { AMBER } else { BORDER },
            if saved { AMBER } else { INK },
        );
        self.hits.push(HitAction {
            rect: save_r,
            action: Action::ToggleSave(media.clone()),
        });
        y += 108;

        // Overview
        if let Some(ref ov) = media.overview {
            if !ov.is_empty() {
                let lines = wrap_lines(&fonts.regular(24.0), ov, 664, 7);
                for l in &lines {
                    fonts.regular(24.0).draw(c, l, 28, y, INK_DIM);
                    y += 33;
                }
                y += 18;
            }
        }

        if loading {
            fonts.medium(24.0).draw(c, "Loading details…", 28, y + 20, AMBER);
            y += 50;
        }
        if let Some(ref err) = error {
            fonts.medium(22.0).draw(c, &truncate(&fonts.medium(22.0), err, 660), 28, y + 20, DANGER);
            let r = Rect::new(28, y + 40, 220, y + 100);
            outline_pill(c, &fonts.bold(22.0), r, "Try again", SURFACE, AMBER, AMBER);
            self.hits.push(HitAction {
                rect: r,
                action: Action::RetryDetail,
            });
            y += 120;
        }

        // TV Episodes section
        if media.kind() == "tv" {
            fonts.bold(32.0).draw(c, "Episodes", 28, y + 32, INK);
            y += 50;

            if let Some(ref seasons) = media.seasons {
                let mut sx = 28;
                let mut sy = y;
                for s in seasons {
                    let lbl = format!("S{}", s.season_number);
                    let w = (fonts.bold(22.0).width(&lbl) + 44).max(88);
                    if sx + w > 692 {
                        sx = 28;
                        sy += 64;
                    }
                    let sr = Rect::new(sx, sy, sx + w, sy + 52);
                    let active = s.season_number == season;
                    outline_pill(
                        c,
                        &fonts.bold(22.0),
                        sr,
                        &lbl,
                        if active { AMBER } else { SURFACE },
                        if active { AMBER } else { BORDER },
                        if active { BG_BLACK } else { INK },
                    );
                    self.hits.push(HitAction {
                        rect: sr,
                        action: Action::SelectSeason(s.season_number),
                    });
                    sx += w + 12;
                }
                y = sy + 72;
            }

            if ep_loading {
                fonts.medium(24.0).draw(c, "Loading episodes…", 28, y + 30, AMBER);
            } else {
                for ep in &episodes {
                    let er = Rect::new(28, y, 692, y + 132);
                    if er.y1 > BODY_TOP && er.y0 < H as i32 {
                        panel(c, er, 18.0, SURFACE, BORDER);
                        let ep_lbl = format!("EPISODE {}", ep.episode_number);
                        fonts.bold(17.0).draw(c, &ep_lbl, er.x0 + 20, er.y0 + 34, AMBER);
                        if let Some(ref p) = ep.play_url {
                            if self.store.resume_secs(p) > 0 {
                                fonts.medium(18.0).draw(c, "Resume", er.x1 - 104, er.y0 + 34, INK_DIM);
                            }
                        }
                        let name = ep
                            .name
                            .clone()
                            .unwrap_or_else(|| format!("Episode {}", ep.episode_number));
                        fonts
                            .bold(25.0)
                            .draw(c, &truncate(&fonts.bold(25.0), &name, 560), er.x0 + 20, er.y0 + 70, INK);
                        if let Some(ref ov) = ep.overview {
                            fonts.regular(19.0).draw(
                                c,
                                &truncate(&fonts.regular(19.0), ov, 560),
                                er.x0 + 20,
                                er.y0 + 104,
                                MUTED,
                            );
                        }
                        draw_play_icon(c, (er.x1 - 36) as f32, (er.y0 + 66) as f32, 11.0, AMBER);
                        if let Some(ref path) = ep.play_url {
                            self.hits.push(HitAction {
                                rect: er,
                                action: Action::PlayEpisode(
                                    media.clone(),
                                    path.clone(),
                                    format!("S{season} E{}", ep.episode_number),
                                ),
                            });
                        }
                    }
                    y += 148;
                }
            }
        }
    }

    fn draw_player(&mut self, c: &mut Canvas, fonts: &Fonts) -> Option<Rect> {
        let ScreenMode::Player(p) = &mut self.mode else { return None };

        let (frame, status, error, servers, sel_srv, qual) = {
            let st = p.player.state.lock().unwrap();
            (
                st.frame.clone(),
                st.status.clone(),
                st.error.clone(),
                st.servers.clone(),
                st.selected_server,
                st.quality_label.clone(),
            )
        };

        let show_overlay = p.controls_visible || p.show_servers || error.is_some() || frame.is_none();
        let need_full_clear = show_overlay || p.controls_drawn || !status.is_empty();
        if need_full_clear {
            c.fill(c.bounds(), BG_BLACK);
        }

        let video_rect = Rect::new(0, 72, W as i32, H as i32);
        let mut blitted = None;
        if let Some(ref f) = frame {
            blitted = Some(blit_video(c, f, video_rect, self.store.landscape_player));
        }

        if let Some(ref err) = error {
            fonts
                .bold(30.0)
                .centered(c, "Playback unavailable", 40, W as i32 - 40, 680, INK);
            let lines = wrap_lines(&fonts.regular(23.0), err, 620, 4);
            for (i, l) in lines.iter().enumerate() {
                fonts
                    .regular(23.0)
                    .centered(c, l, 40, W as i32 - 40, 730 + i as i32 * 32, MUTED);
            }
        } else if !status.is_empty() && frame.is_none() {
            fonts
                .bold(28.0)
                .centered(c, &status, 40, W as i32 - 40, 760, AMBER);
            fonts.regular(22.0).centered(
                c,
                p.player.request.media.display_title(),
                40,
                W as i32 - 40,
                806,
                INK_DIM,
            );
        } else if !status.is_empty() {
            // Subtle floating pill during seek below y = 156 so it never overlaps top buttons!
            let pill = Rect::new(200, BODY_TOP + 8, 520, BODY_TOP + 58);
            outline_pill(c, &fonts.bold(21.0), pill, &status, BG_OBSIDIAN, AMBER, AMBER);
        }

        if show_overlay {
            p.controls_drawn = true;
            // Top bar (y = 80..146, below 72 px trusted notch bar)
            outline_pill(
                c,
                &fonts.medium(24.0),
                Rect::new(24, SAFE_TOP, 188, HEADER_BOT),
                "‹ Back",
                SURFACE,
                BORDER,
                INK,
            );
            outline_pill(
                c,
                &fonts.medium(21.0),
                Rect::new(428, SAFE_TOP, 560, HEADER_BOT),
                "Servers",
                SURFACE,
                BORDER,
                AMBER,
            );
            outline_pill(
                c,
                &fonts.medium(21.0),
                Rect::new(568, SAFE_TOP, 696, HEADER_BOT),
                if self.store.landscape_player { "Wide" } else { "Port" },
                SURFACE,
                BORDER,
                INK,
            );

            // Bottom cinema deck (title + 5-button transport + draggable scrub bar)
            let bot_bg = Rect::new(0, 1150, W as i32, H as i32);
            darken_gradient(c, bot_bg, 0.0, 0.94);

            if frame.is_some() {
                outline_pill(c, &fonts.bold(22.0), Rect::new(24, 1214, 140, 1300), "-1m", SURFACE, BORDER, INK);
                outline_pill(c, &fonts.bold(22.0), Rect::new(150, 1214, 266, 1300), "-15s", SURFACE, BORDER, INK);
                let paused = p.player.paused.load(Relaxed);
                let play_btn = Rect::new(278, 1204, 442, 1310);
                if paused {
                    pill_button_with_play(c, &fonts.bold(28.0), play_btn, "Play", AMBER, BG_BLACK);
                } else {
                    pill_button_with_pause(c, &fonts.bold(28.0), play_btn, "Pause", AMBER, BG_BLACK);
                }
                outline_pill(c, &fonts.bold(22.0), Rect::new(454, 1214, 570, 1300), "+15s", SURFACE, BORDER, INK);
                outline_pill(c, &fonts.bold(22.0), Rect::new(580, 1214, 696, 1300), "+1m", SURFACE, BORDER, INK);
            }

            let title = truncate(&fonts.bold(27.0), p.player.request.media.display_title(), 648);
            fonts.bold(27.0).draw(c, &title, 36, 1356, INK);

            let srv_name = servers.get(sel_srv).map(|s| s.label.as_str()).unwrap_or("");
            let sub = format!("{}  ·  {}  {}", p.player.request.label, srv_name, qual);
            fonts.medium(20.0).draw(c, &sub, 36, 1388, AMBER);

            let shown_ms = if p.scrubbing {
                p.scrub_ms
            } else {
                p.player.position_ms.load(Relaxed)
            };
            let pos_s = shown_ms / 1000;
            let dur_s = p.player.duration_ms.load(Relaxed) / 1000;

            let bar = Rect::new(44, 1446, 676, 1464);
            c.round_rect(bar, 9.0, BORDER);
            let frac = if dur_s > 0 {
                (pos_s as f32 / dur_s as f32).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let fill_w = (bar.width() as f32 * frac) as i32;
            if fill_w > 0 {
                c.round_rect(Rect::new(bar.x0, bar.y0, bar.x0 + fill_w, bar.y1), 9.0, AMBER);
            }
            let thumb_r = if p.scrubbing { 22.0 } else { 15.0 };
            c.circle((bar.x0 + fill_w) as f32, (bar.y0 + 9) as f32, thumb_r, INK);

            // Live floating timestamp bubble while scrubbing!
            if p.scrubbing {
                let lbl = format!("{} / {}", format_time(pos_s), format_time(dur_s));
                let bw = fonts.bold(24.0).width(&lbl) + 40;
                let bx = (bar.x0 + fill_w - bw / 2).clamp(24, W as i32 - 24 - bw);
                pill_button(
                    c,
                    &fonts.bold(24.0),
                    Rect::new(bx, 1382, bx + bw, 1430),
                    &lbl,
                    AMBER,
                    BG_BLACK,
                );
            }

            fonts.medium(22.0).draw(c, &format_time(pos_s), 44, 1514, INK);
            let dur_str = format_time(dur_s);
            let dw = fonts.medium(22.0).width(&dur_str);
            fonts.medium(22.0).draw(c, &dur_str, 676 - dw, 1514, MUTED);
        } else {
            p.controls_drawn = false;
        }

        // Server picker overlay
        if p.show_servers {
            darken_gradient(c, c.bounds(), 0.78, 0.78);
            let modal = Rect::new(50, 170, 670, 260 + (servers.len().min(8) as i32) * 96 + 40);
            panel(c, modal, 26.0, BG_OBSIDIAN, BORDER);
            fonts.bold(30.0).draw(c, "Streaming Servers", 80, 224, INK);
            for (i, srv) in servers.iter().take(8).enumerate() {
                let r = Rect::new(80, 260 + i as i32 * 96, 640, 340 + i as i32 * 96);
                let active = i == sel_srv;
                panel(
                    c,
                    r,
                    18.0,
                    if active { AMBER_DARK } else { SURFACE },
                    if active { AMBER } else { BORDER },
                );
                let sf = fonts.bold(24.0);
                sf.draw(c, &srv.label, r.x0 + 24, center_baseline(&sf, r), if active { AMBER } else { INK });
                if let Some(ref q) = srv.quality {
                    let qf = fonts.medium(20.0);
                    let qw = qf.width(q);
                    qf.draw(c, q, r.x1 - 24 - qw, center_baseline(&qf, r), MUTED);
                }
            }
        }

        if !need_full_clear {
            blitted
        } else {
            None
        }
    }
}

enum Wake {
    Input(violet::device::Event),
    Frame,
}

fn main() {
    let mut screen = Screen::open().expect("no screen");
    let events = violet::events().expect("no events");
    let (wake_tx, wake_rx) = mpsc::channel::<Wake>();
    let input_tx = wake_tx.clone();
    thread::spawn(move || {
        while let Ok(e) = events.recv() {
            if input_tx.send(Wake::Input(e)).is_err() {
                break;
            }
        }
    });
    let frame_tx = wake_tx;
    let frame_wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = frame_tx.send(Wake::Frame);
    });

    let fonts = Fonts::load();
    let mut canvas = screen.canvas();
    let mut app = App::new(frame_wake);

    loop {
        app.poll_bg();
        if app.dirty {
            let partial = app.draw(&mut canvas, &fonts);
            if let Some(r) = partial {
                screen.show(&canvas, r);
            } else {
                screen.show_all(&canvas);
            }
            app.dirty = false;
        }

        let timeout = if app.discover_loading {
            Duration::from_millis(25)
        } else {
            Duration::from_millis(50)
        };

        if let Ok(first) = wake_rx.recv_timeout(timeout) {
            let mut msg = Some(first);
            while let Some(w) = msg {
                match w {
                    Wake::Frame => {
                        app.dirty = true;
                    }
                    Wake::Input(e) => {
                        if e.focus_gained() {
                            app.dirty = true;
                        } else if e.low_memory() {
                            app.images.clear();
                        } else if e.kind == TOUCH_DOWN || e.kind == TOUCH_MOVE || e.kind == TOUCH_UP
                        {
                            app.handle_touch(e.kind, e.x, e.y);
                        }
                    }
                }
                msg = wake_rx.try_recv().ok();
            }
        }
    }
}
