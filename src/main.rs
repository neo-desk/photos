//! Photos: view pictures.
//!
//!     cargo run -p neo-photos -- picture.jpg     # or a folder of pictures
//!     cargo run -p neo-photos -- --snapshot target/snapshots
//!
//! Scroll or pinch to zoom, drag to move around, double-click to switch
//! between fitting the window and actual size. Left and Right walk through
//! the other pictures in the folder. `+` `-` zoom, `0` fits, `1` is actual
//! size, `R` turns the picture, `P` pauses an animation, and Delete moves it
//! to the Trash.
//!
//! Reads PNG, JPEG, GIF, WebP, BMP, TIFF and ICO everywhere, playing
//! animated GIFs and WebPs,
//! and on macOS anything the system can, including HEIC.

// Release builds on Windows open no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod decode;

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Instant;

use neo::frp::{self, Behavior, Sink, Time};
use neo::prelude::*;
use neo::{Cx, CursorIcon, DrawCx, Event, EventCx, Image, Inputs, Key, KeyEvent, Limits, Outputs, Point, PointerButton, Reactive, Rect, Size, Status, Widget};
use neo_desktop::control::{Commands, Effect, Reply};
use neo_desktop::fs::{has_extension, human_size, move_to_trash, natural_cmp, reveal, IMAGE_EXTENSIONS};
use neo_desktop::reactive::Shared;
use neo_desktop::ui::notice;
use neo_desktop::{Desktop, DesktopMsg};
use serde_json::json;

use decode::Decoded;

/// The most a picture can be magnified.
const MAX_SCALE: f32 = 16.0;
/// How much the zoom buttons and keys change the scale.
const STEP: f32 = 1.25;

/// How the picture sits in the viewer.
#[derive(Clone, Copy, Debug, PartialEq)]
struct View {
    /// Logical pixels per picture pixel. `None` fits the picture to the viewer.
    scale: Option<f32>,
    /// How far the picture's centre is from the viewer's.
    pan: Point,
    /// Quarter turns clockwise.
    turns: u8,
}

impl View {
    const FIT: View = View { scale: None, pan: Point::ZERO, turns: 0 };

    /// The picture's size as shown, after turning.
    fn shown(&self, image: Size) -> Size {
        if self.turns % 2 == 1 { Size::new(image.h, image.w) } else { image }
    }

    /// The scale that fits the whole picture, never magnifying a small one.
    fn fit_scale(&self, image: Size, viewer: Size) -> f32 {
        let s = self.shown(image);
        if s.w <= 0.0 || s.h <= 0.0 {
            return 1.0;
        }
        (viewer.w / s.w).min(viewer.h / s.h).min(1.0)
    }

    fn scale_in(&self, image: Size, viewer: Size) -> f32 {
        self.scale.unwrap_or_else(|| self.fit_scale(image, viewer))
    }

    /// Where the picture is drawn, in the viewer's own coordinates.
    fn rect(&self, image: Size, viewer: Size) -> Rect {
        let scale = self.scale_in(image, viewer);
        let s = self.shown(image);
        let (w, h) = (s.w * scale, s.h * scale);
        Rect::new((viewer.w - w) * 0.5 + self.pan.x, (viewer.h - h) * 0.5 + self.pan.y, w, h)
    }

    /// Keeps the picture from being dragged out of sight: centred on an
    /// axis where it fits, edge to edge at most where it does not.
    fn clamped(mut self, image: Size, viewer: Size) -> Self {
        let scale = self.scale_in(image, viewer);
        let s = self.shown(image);
        let limit = |shown: f32, room: f32| ((shown * scale - room) * 0.5).max(0.0);
        let (lx, ly) = (limit(s.w, viewer.w), limit(s.h, viewer.h));
        self.pan = Point::new(self.pan.x.clamp(-lx, lx), self.pan.y.clamp(-ly, ly));
        self
    }

    /// Zooms by `factor`, keeping the point `about` (measured from the
    /// viewer's centre) over the same part of the picture.
    fn zoomed(self, factor: f32, about: Point, image: Size, viewer: Size) -> Self {
        let fit = self.fit_scale(image, viewer);
        let old = self.scale_in(image, viewer);
        let new = (old * factor).clamp(fit.min(0.05), MAX_SCALE);
        // Zooming out to where it fits goes back to following the window.
        if new <= fit * 1.001 {
            return View { scale: None, pan: Point::ZERO, ..self };
        }
        let k = new / old;
        let pan = Point::new(about.x - (about.x - self.pan.x) * k, about.y - (about.y - self.pan.y) * k);
        View { scale: Some(new), pan, ..self }.clamped(image, viewer)
    }
}

#[derive(Clone, Debug)]
enum Msg {
    /// A picture was read on its own thread.
    Loaded(PathBuf, Result<Decoded, String>),
    Step(isize),
    View(View),
    ViewerSize(Size),
    Zoom(f32),
    Fit,
    Actual,
    Turn(u8),
    Reveal,
    Trash,
    PlayPause,
    /// Show this picture, or the first of this folder, with the others
    /// beside it to walk through.
    Open(PathBuf),
    /// `photos.showing`, answered through its reply.
    Showing(Reply),
    /// The Settings entry and panel every Neo app has.
    Desktop(DesktopMsg),
}

/// What Photos can be asked to do by name: from a key in its settings
/// file, a hook, or `neo run photos.…`.
fn commands() -> Commands<Msg> {
    Commands::new("neo-photos", "photos")
        .with("open", "path: path", "Shows the picture at the path, or the first picture of the folder there, with the pictures beside it to walk through.", |a| Ok(Msg::Open(a.path(0)?)))
        .effect(Effect::Change)
        .add("next", "Shows the next picture in the folder.", || Msg::Step(1))
        .effect(Effect::Change)
        .add("previous", "Shows the picture before this one in the folder.", || Msg::Step(-1))
        .effect(Effect::Change)
        .with("step", "n: integer", "Moves n pictures on through the folder, or back if n is negative.", |a| Ok(Msg::Step(a.number(0)? as isize)))
        .effect(Effect::Change)
        .add("zoom.in", "Magnifies the picture a step.", || Msg::Zoom(STEP))
        .effect(Effect::Change)
        .add("zoom.out", "Shrinks the picture a step.", || Msg::Zoom(1.0 / STEP))
        .effect(Effect::Change)
        .with("zoom", "factor: number", "Zooms by the factor: 2 doubles the size, 0.5 halves it.", |a| Ok(Msg::Zoom(a.number(0)? as f32)))
        .effect(Effect::Change)
        .add("fit", "Fits the whole picture in the window.", || Msg::Fit)
        .effect(Effect::Change)
        .add("actual-size", "Shows the picture at its actual size.", || Msg::Actual)
        .effect(Effect::Change)
        .add("turn.right", "Turns the picture a quarter turn clockwise.", || Msg::Turn(1))
        .effect(Effect::Change)
        .add("turn.left", "Turns the picture a quarter turn anticlockwise.", || Msg::Turn(3))
        .effect(Effect::Change)
        .add("play-pause", "Pauses an animated picture, or plays it again.", || Msg::PlayPause)
        .effect(Effect::Change)
        .add("reveal", "Shows the picture in its folder.", || Msg::Reveal)
        .effect(Effect::Change)
        .add("trash", "Moves the picture to the Trash.", || Msg::Trash)
        .effect(Effect::Change)
        .query("showing", "", "{path: path, number: integer, count: integer, width?: integer, height?: integer}", "The picture showing, which of the folder's pictures it is (1 for the first) and how many there are, and its size in pixels once it has been read.", |_, reply| Ok(Msg::Showing(reply)))
        .effect(Effect::Read)
        .event("opened", "path: path, width: integer, height: integer, frames: integer", "A picture was read and is showing; frames is 0 for a still one.")
        .event("unreadable", "path: path, error: text", "A picture could not be read.")
        .event("trashed", "path: path", "A picture was moved to the Trash.")
        .desktop(Msg::Desktop)
}

/// The pictures beside `path`, and where `path` is among them. A folder
/// gives its own pictures.
fn siblings(path: &Path) -> (Vec<PathBuf>, usize) {
    let dir = if path.is_dir() { path } else { path.parent().unwrap_or(Path::new(".")) };
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_file() && has_extension(p, IMAGE_EXTENSIONS)).collect();
    // A file opened by name is shown even if its extension is unusual.
    if path.is_file() && !files.iter().any(|f| f == path) {
        files.push(path.to_path_buf());
    }
    let name = |p: &PathBuf| p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    files.sort_by(|a, b| natural_cmp(&name(a), &name(b)));
    let index = files.iter().position(|f| f == path).unwrap_or(0);
    (files, index)
}

/// The pictures in the folder, in the order Files shows them, and which
/// one is showing: a fold over the walk through them.
#[derive(Clone, Debug, Default, PartialEq)]
struct Folder {
    files: Vec<PathBuf>,
    index: usize,
}

/// A move through the folder.
#[derive(Clone, Debug)]
enum Walk {
    Step(isize),
    /// A picture or folder was opened: the pictures beside it.
    Open(Vec<PathBuf>, usize),
    /// This picture is in the Trash now.
    Removed(PathBuf),
}

impl Folder {
    fn at(path: Option<&Path>) -> Self {
        let (files, index) = path.map(siblings).unwrap_or_default();
        Self { files, index }
    }

    fn path(&self) -> Option<&PathBuf> {
        self.files.get(self.index)
    }

    /// The folder after `walk`, and whether a picture is to be read for it.
    fn walked(&self, walk: &Walk) -> (Folder, bool) {
        let mut f = self.clone();
        match walk {
            Walk::Step(by) => {
                if f.files.len() <= 1 {
                    return (f, false);
                }
                let n = f.files.len() as isize;
                f.index = (f.index as isize + by).rem_euclid(n) as usize;
            }
            Walk::Open(files, index) => (f.files, f.index) = (files.clone(), *index),
            Walk::Removed(path) => {
                f.files.retain(|p| p != path);
                f.index = f.index.min(f.files.len().saturating_sub(1));
            }
        }
        (f, true)
    }
}

/// The picture on screen and the one being read: a fold over the reads
/// asked for and the answers that come back from their threads.
#[derive(Clone, Debug, Default)]
struct Picture {
    current: Option<Rc<Decoded>>,
    /// The path being read, so a slow answer for another picture is dropped.
    loading: Option<PathBuf>,
    error: Option<String>,
}

#[derive(Clone, Debug)]
enum Read {
    /// Start reading this picture, or show none. The one on screen stays
    /// until the new one is ready, unless `clear` (it went to the Trash).
    Start { path: Option<PathBuf>, clear: bool },
    /// What reading a picture gave.
    Answer(PathBuf, Result<Decoded, String>),
}

impl Picture {
    fn image_size(&self) -> Size {
        self.current.as_ref().map_or(Size::ZERO, |d| Size::new(d.image.width() as f32, d.image.height() as f32))
    }

    /// Whether `path` is the answer waited for.
    fn awaits(&self, path: &Path) -> bool {
        self.loading.as_deref() == Some(path)
    }

    fn step(&self, read: Read) -> Picture {
        let mut p = self.clone();
        match read {
            Read::Start { path: None, .. } => {
                p.current = None;
                p.loading = None;
            }
            Read::Start { path: Some(path), clear } => {
                if clear {
                    p.current = None;
                }
                p.loading = Some(path);
                p.error = None;
            }
            Read::Answer(path, result) => {
                if !p.awaits(&path) {
                    return p;
                }
                p.loading = None;
                match result {
                    Ok(decoded) => p.current = Some(Rc::new(decoded)),
                    Err(e) => {
                        p.current = None;
                        p.error = Some(e);
                    }
                }
            }
        }
        p
    }
}

/// A change to how the picture sits.
#[derive(Clone, Copy, Debug)]
enum Look {
    Set(View),
    Viewer(Size),
    Zoom(f32),
    Fit,
    Actual,
    Turn(u8),
    /// A new picture is showing: it fits again.
    Fresh,
}

impl View {
    /// The view after `look`, for a picture of `image` pixels in a viewer
    /// of `viewer`.
    fn looked(self, look: Look, image: Size, viewer: Size) -> View {
        match look {
            Look::Set(v) => v.clamped(image, viewer),
            Look::Viewer(s) => self.clamped(image, s),
            Look::Zoom(factor) => self.zoomed(factor, Point::ZERO, image, viewer),
            Look::Fit => View { scale: None, pan: Point::ZERO, ..self },
            Look::Actual => View { scale: Some(1.0), ..self }.clamped(image, viewer),
            Look::Turn(by) => View { turns: (self.turns + by) % 4, pan: Point::ZERO, ..self }.clamped(image, viewer),
            Look::Fresh => View::FIT,
        }
    }
}

/// Where an animation is: how long it had played when it was last
/// paused or started, and since when it has played on. Which frame shows
/// is a behavior of time worked out from this.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Clock {
    at: Time,
    elapsed: f64,
    playing: bool,
}

impl Clock {
    const START: Clock = Clock { at: 0.0, elapsed: 0.0, playing: true };

    /// How long the animation has played, at `t`.
    fn played(&self, t: Time) -> f64 {
        self.elapsed + if self.playing { (t - self.at).max(0.0) } else { 0.0 }
    }

    fn toggled(&self, t: Time) -> Clock {
        Clock { at: t, elapsed: self.played(t), playing: !self.playing }
    }
}

/// The frame showing once an animation whose frames stay up for `delays`
/// seconds has played for `played` seconds, round and round.
fn frame_at(delays: &[f64], played: f64) -> usize {
    let total: f64 = delays.iter().sum();
    if delays.is_empty() || total <= 0.0 {
        return 0;
    }
    let mut left = played.rem_euclid(total);
    for (i, d) in delays.iter().enumerate() {
        if left < *d {
            return i;
        }
        left -= d;
    }
    delays.len() - 1
}

/// Photos, as it starts.
struct Photos {
    desktop: Desktop,
    folder: Folder,
}

impl Photos {
    fn new(path: Option<PathBuf>) -> Self {
        Self { desktop: Desktop::load(), folder: Folder::at(path.as_deref()) }
    }
}

/// What a running Photos shows, for tests and snapshots to look at.
#[cfg_attr(not(test), allow(dead_code))]
struct Running {
    folder: Behavior<Folder>,
    picture: Behavior<Picture>,
    view: Behavior<View>,
    clock: Behavior<Clock>,
    /// The frame of an animation showing: a behavior of time while it plays.
    frame: Behavior<usize>,
    shared: Shared<Msg>,
}

fn only<T: Clone + 'static>(event: &frp::Event<Msg>, f: impl Fn(Msg) -> Option<T> + 'static) -> frp::Event<T> {
    event.filter_map(f)
}

impl Reactive for Photos {
    type Message = Msg;
    type Handle = Running;

    fn build(self, io: Inputs<Msg>) -> (Outputs<Msg>, Running) {
        let shared = Shared::with(&io, self.desktop, commands(), only(&io.ui, |m| if let Msg::Desktop(d) = m { Some(d) } else { None }));
        let ui = &io.ui;

        // Opening a path reads its folder when it is asked for; one that is
        // not there says so instead.
        let opened = only(ui, |m| if let Msg::Open(p) = m { Some(p) } else { None }).map(|path| {
            let path = std::path::absolute(&path).unwrap_or(path);
            if path.exists() { Ok(siblings(&path)) } else { Err(format!("{} does not exist.", path.display())) }
        });

        // Trashing is done after the moment it is asked for, and what came
        // of it is an event of its own.
        let trashed_sink = Sink::<(PathBuf, Result<(), String>)>::new();
        let trashed = trashed_sink.event();

        // The walk through the folder, and the folder: a fold over it.
        let walk = only(ui, |m| if let Msg::Step(by) = m { Some(Walk::Step(by)) } else { None })
            .merge(&opened.filter_map(|r| r.ok()).map(|(files, index)| Walk::Open(files, index)))
            .merge(&trashed.filter_map(|(path, r)| r.ok().map(|()| Walk::Removed(path))));
        let folder = walk.fold(self.folder, |f, w| f.walked(&w).0);

        // A picture is read when the app starts and whenever the walk lands
        // on another; one that went to the Trash leaves the screen at once.
        let reads = io
            .started
            .snapshot(&folder, |_, f| Read::Start { path: f.path().cloned(), clear: false })
            .merge(&walk.snapshot(&folder, |w, f| {
                let (next, go) = f.walked(&w);
                go.then(|| Read::Start { path: next.path().cloned(), clear: matches!(w, Walk::Removed(_)) })
            }).filter_map(|r| r));
        let answers = only(ui, |m| if let Msg::Loaded(path, r) = m { Some((path, r)) } else { None });
        let picture = reads.merge(&answers.map(|(path, r)| Read::Answer(path, r))).fold(Picture::default(), |p, r| p.step(r));
        // The answer waited for, as opposed to a slow one for a picture
        // since walked past.
        let accepted = answers.snapshot(&picture, |(path, r), p| p.awaits(&path).then_some((path, r))).filter_map(|a| a);

        // Each read is done on a thread of its own, which answers through
        // the proxy the app was started with.
        let proxy = io.started.map(Some).hold(None);
        reads
            .filter_map(|r| if let Read::Start { path: Some(path), .. } = r { Some(path) } else { None })
            .listen(move |path| {
                if let Some(proxy) = proxy.sample() {
                    std::thread::spawn(move || {
                        let result = decode::decode(&path);
                        proxy.send(Msg::Loaded(path, result));
                    });
                }
            })
            .forever();
        only(ui, |m| matches!(m, Msg::Trash).then_some(()))
            .snapshot(&folder, |(), f| f.path().cloned())
            .filter_map(|p| p)
            .listen(move |path| {
                let result = move_to_trash(&path).map(|_| ()).map_err(|e| e.to_string());
                trashed_sink.send((path, result));
            })
            .forever();
        only(ui, |m| matches!(m, Msg::Reveal).then_some(()))
            .snapshot(&folder, |(), f| f.path().cloned())
            .filter_map(|p| p)
            .listen(|path| {
                let _ = reveal(&path);
            })
            .forever();

        // What happened, for `neo watch` and hooks.
        shared.emit(&accepted.filter_map(|(path, r)| r.ok().map(|d| (path, d))), "opened", |(path, d)| json!({ "path": path, "width": d.width, "height": d.height, "frames": d.frames.len() }));
        shared.emit(&accepted.filter_map(|(path, r)| r.err().map(|e| (path, e))), "unreadable", |(path, e)| json!({ "path": path, "error": e }));
        shared.emit(&trashed.filter_map(|(path, r)| r.ok().map(|()| path)), "trashed", |path| json!({ "path": path }));

        // `photos.showing`: the picture the walk is on, and its size once
        // it has been read (until then the one on screen is the last).
        only(ui, |m| if let Msg::Showing(r) = m { Some(r) } else { None })
            .snapshot(&folder.zip(&picture, |f, p| (f, p)), |reply, now| (reply, now))
            .listen(|(reply, (folder, picture))| match folder.path() {
                Some(path) => {
                    let read = picture.current.as_ref().filter(|_| picture.loading.is_none());
                    reply.send(json!({ "path": path, "number": folder.index + 1, "count": folder.files.len(), "width": read.map(|d| d.width), "height": read.map(|d| d.height) }));
                }
                None => reply.fail("No picture is showing."),
            })
            .forever();

        // How the picture sits: a fold over the changes to it, each worked
        // out for the picture and the viewer as they are.
        let viewer_sizes = only(ui, |m| if let Msg::ViewerSize(s) = m { Some(s) } else { None });
        let viewer = viewer_sizes.hold(Size::new(800.0, 500.0));
        let looks = only(ui, |m| match m {
            Msg::View(v) => Some(Look::Set(v)),
            Msg::ViewerSize(s) => Some(Look::Viewer(s)),
            Msg::Zoom(f) => Some(Look::Zoom(f)),
            Msg::Fit => Some(Look::Fit),
            Msg::Actual => Some(Look::Actual),
            Msg::Turn(by) => Some(Look::Turn(by)),
            _ => None,
        })
        .merge(&accepted.map(|_| Look::Fresh));
        let sizes = picture.map(|p| p.image_size()).zip(&viewer, |image, viewer| (image, viewer));
        let view = looks.snapshot(&sizes, |look, (image, viewer)| (look, image, viewer)).fold(View::FIT, |v, (look, image, viewer)| v.looked(look, image, viewer));

        // An animation plays from each answer that comes, and pauses and
        // plays again when asked; the frame showing is a behavior of time
        // while it plays, so frames are drawn only then.
        let restarts = answers.map(|_| None);
        let toggles = only(ui, |m| matches!(m, Msg::PlayPause).then_some(Some(())));
        let clock = restarts.merge(&toggles).snapshot(&io.time, |r, t| (r, t)).fold(Clock::START, |c, (toggle, t)| match toggle {
            Some(()) => c.toggled(t),
            None => Clock { at: t, ..Clock::START },
        });
        let delays: Behavior<Rc<[f64]>> = picture.map(|p| p.current.as_ref().map(|d| d.frames.iter().map(|f| f.delay.as_secs_f64()).collect()).unwrap_or_else(|| Rc::from([])));
        let time = io.time.clone();
        let frame = clock
            .zip(&delays, move |c, delays| {
                if c.playing && !delays.is_empty() {
                    time.map(move |t| frame_at(&delays, c.played(t)))
                } else {
                    Behavior::constant(frame_at(&delays, c.played(0.0)))
                }
            })
            .switch();
        let playing = clock.map(|c| c.playing);

        // What is said under the picture: what the last walk, trash or key
        // came to.
        let control = shared.control.clone();
        let failures = shared.poll.delay().filter_map(move |()| control.with(|c| c.take_failure())).map(|e| Some((Tone::Bad, e)));
        let status = walk
            .snapshot(&folder, |w, f| matches!(w, Walk::Step(_)) && f.walked(&w).1)
            .filter_map(|moved| moved.then_some(None))
            .merge(&opened.map(|r| r.err().map(|e| (Tone::Bad, e))))
            .merge(&trashed.map(|(path, r)| {
                let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                Some(match r {
                    Ok(()) => (Tone::Good, format!("Moved {name} to the Trash.")),
                    Err(e) => (Tone::Bad, format!("Could not move {name} to the Trash: {e}")),
                })
            }))
            .merge(&failures)
            .hold(None);

        let screen = folder
            .zip(&picture, |folder, picture| (folder, picture))
            .zip(&view.zip(&viewer, |v, s| (v, s)), |a, b| (a, b))
            .zip(&frame.zip(&playing, |f, p| (f, p)), |a, b| (a, b))
            .zip(&status, |(((folder, picture), (view, viewer)), (frame, playing)), status| Screen { folder, picture, view, viewer, frame, playing, status });
        let content = screen.map(|s| s.content());

        let mut out = Outputs::new(shared.with_settings(&content, "Photos Settings", Msg::Desktop));
        out.title = folder.map(|f| match f.path().and_then(|p| p.file_name()) {
            Some(name) => format!("{} — Photos", name.to_string_lossy()),
            None => "Photos".into(),
        });
        out.window = WindowSettings { size: Size::new(1040.0, 720.0), min_size: Some(Size::new(480.0, 360.0)), app_id: Some("org.neo.Photos".into()), ..Default::default() };
        out.on_key = shared.on_key(keys);
        shared.dress(&mut out, &io, Msg::Desktop);
        (out, Running { folder, picture, view, clock, frame, shared })
    }
}

/// Photos' own keys, for a press no widget and no binding took.
fn keys(k: &KeyEvent) -> Option<Msg> {
    match &k.key {
        Key::Left | Key::PageUp => Some(Msg::Step(-1)),
        Key::Right | Key::PageDown | Key::Space => Some(Msg::Step(1)),
        Key::Delete => Some(Msg::Trash),
        Key::Backspace if k.modifiers.command() => Some(Msg::Trash),
        Key::Character(c) => match c.as_str() {
            "+" | "=" => Some(Msg::Zoom(STEP)),
            "-" | "_" => Some(Msg::Zoom(1.0 / STEP)),
            "0" => Some(Msg::Fit),
            "1" => Some(Msg::Actual),
            "r" => Some(Msg::Turn(if k.modifiers.shift { 3 } else { 1 })),
            "p" => Some(Msg::PlayPause),
            _ => None,
        },
        _ => None,
    }
}

/// Everything the window shows, at one moment.
struct Screen {
    folder: Folder,
    picture: Picture,
    view: View,
    viewer: Size,
    frame: usize,
    playing: bool,
    status: Option<(Tone, String)>,
}

impl Screen {
    /// The window's content, which the settings panel goes over.
    fn content(&self) -> Element<Msg> {
        let current = self.picture.current.as_deref();
        let has = current.is_some();
        let animated = current.is_some_and(|d| !d.frames.is_empty());
        let many = self.folder.files.len() > 1;
        let path = self.folder.path();
        let tool = |glyph, m: Msg, enabled: bool| icon_button(glyph, 34.0).kind(ButtonKind::Ghost).on_press_maybe(enabled.then_some(m));
        let scale = self.view.scale_in(self.picture.image_size(), self.viewer);
        let zoom_label = if has { format!("{:.0}%", scale * 100.0) } else { "—".into() };
        let toolbar = row()
            .spacing(4.0)
            .align(Align::Center)
            .width(Length::Fill)
            .padding([12.0, 0.0])
            .push(tool(icons::CHEVRON_LEFT, Msg::Step(-1), many))
            .push(tool(icons::CHEVRON_RIGHT, Msg::Step(1), many))
            .push(Space::fill_x())
            .push(tool(icons::ZOOM_OUT, Msg::Zoom(1.0 / STEP), has))
            .push(Button::new(text(zoom_label).mono().role(TextRole::Caption)).kind(ButtonKind::Ghost).padding([8.0, 8.0]).width(64.0).on_press_maybe(has.then_some(if self.view.scale.is_none() { Msg::Actual } else { Msg::Fit })))
            .push(tool(icons::ZOOM_IN, Msg::Zoom(STEP), has))
            .push(tool(icons::MAXIMIZE, Msg::Fit, has && self.view.scale.is_some()))
            .push(Space::new(8.0, 0.0))
            .push_if(animated, || icon_button(if self.playing { icons::PAUSE } else { icons::PLAY }, 34.0).kind(ButtonKind::Ghost).on_press(Msg::PlayPause).into())
            .push_if(animated, || Space::new(8.0, 0.0).into())
            .push(tool(icons::ROTATE_CCW, Msg::Turn(3), has))
            .push(tool(icons::ROTATE_CW, Msg::Turn(1), has))
            .push(Space::new(8.0, 0.0))
            .push(tool(icons::FOLDER_SEARCH, Msg::Reveal, path.is_some()))
            .push(tool(icons::TRASH_2, Msg::Trash, path.is_some()));

        let body: Element<Msg> = match (current, &self.picture.error) {
            (Some(d), _) => Element::new(Viewer { image: d.frames.get(self.frame).map_or(&d.image, |f| &f.image).clone(), view: self.view }),
            (None, Some(e)) => message(icons::IMAGE_OFF, "This picture can't be shown", e.clone()),
            (None, None) if self.picture.loading.is_some() => message(icons::IMAGE, "Opening…", String::new()),
            (None, None) => message(icons::IMAGES, "No picture open", "Open a picture from Files, or start Photos with a file or folder.".into()),
        };

        let mut info = Vec::new();
        if let (Some(d), Some(p)) = (current, path) {
            info.push(format!("{} × {}", d.width, d.height));
            if !d.frames.is_empty() {
                info.push(if d.truncated { format!("first {} frames", d.frames.len()) } else { format!("{} frames", d.frames.len()) });
            }
            if let Ok(meta) = std::fs::metadata(p) {
                info.push(human_size(meta.len()));
            }
        }
        if !self.folder.files.is_empty() {
            info.push(format!("{} of {}", self.folder.index + 1, self.folder.files.len()));
        }
        let mut status = row().spacing(12.0).align(Align::Center).width(Length::Fill).padding([16.0, 8.0]).push(text(info.join("  ·  ")).role(TextRole::Caption).tone(Tone::Muted)).push(Space::fill_x());
        if let Some((tone, msg)) = &self.status {
            status = status.push(notice(*tone, msg.clone()));
        }

        let pane = container(column().width(Length::Fill).height(Length::Fill).push(toolbar).push(Divider::horizontal()).push(body).push(Divider::horizontal()).push(status)).surface(Surface::Card).width(Length::Fill).height(Length::Fill);
        container(pane).padding([0.0, 12.0, 12.0, 12.0]).width(Length::Fill).height(Length::Fill).into()
    }
}

fn message(glyph: neo::theme::Icon, title: &str, detail: String) -> Element<Msg> {
    let mut col = column().spacing(8.0).align(Align::Center).push(icon(glyph).size(36.0).tone(Tone::Faint)).push(text(title).role(TextRole::Strong));
    if !detail.is_empty() {
        col = col.push(container(text(detail).tone(Tone::Muted).align(Align::Center)).max_width(420.0));
    }
    container(col).width(Length::Fill).height(Length::Fill).center().into()
}

#[derive(Default)]
struct ViewerState {
    size: Size,
    /// Where the pointer was at the last drag step.
    dragging: Option<Point>,
    last_click: Option<Instant>,
}

/// Shows the picture and turns scrolling, pinching and dragging into view changes.
struct Viewer {
    image: Image,
    view: View,
}

impl Viewer {
    fn image_size(&self) -> Size {
        Size::new(self.image.width() as f32, self.image.height() as f32)
    }
}

impl Widget<Msg> for Viewer {
    fn width(&self) -> Length {
        Length::Fill
    }

    fn height(&self) -> Length {
        Length::Fill
    }

    fn layout(&mut self, cx: &mut Cx, limits: Limits) -> Size {
        let size = limits.max;
        let st = cx.state::<ViewerState>();
        if st.size != size {
            st.size = size;
            cx.defer(Msg::ViewerSize(size));
        }
        size
    }

    fn draw(&self, cx: &mut DrawCx) {
        let b = cx.bounds();
        let p = cx.theme().palette();
        cx.scene.fill(b, 0.0, p.well, None);
        let r = self.view.rect(self.image_size(), b.size()).translate(b.origin());
        cx.scene.push_clip(b);
        cx.scene.image_turned(&self.image, r, self.view.turns);
        cx.scene.pop_clip();
        cx.scene.push_layer();
    }

    fn event(&mut self, cx: &mut EventCx<Msg>, event: &Event) -> Status {
        let b = cx.bounds();
        let (image, viewer) = (self.image_size(), b.size());
        let from_centre = |p: Point| Point::new(p.x - b.center().x, p.y - b.center().y);
        match event {
            Event::Wheel { pos, delta } if b.contains(*pos) => {
                // Scrolling up zooms in.
                cx.emit(Msg::View(self.view.zoomed((-delta.y * 0.0035).exp(), from_centre(*pos), image, viewer)));
                Status::Captured
            }
            Event::Pinch { pos, factor } if b.contains(*pos) => {
                cx.emit(Msg::View(self.view.zoomed(*factor, from_centre(*pos), image, viewer)));
                Status::Captured
            }
            Event::PointerPressed { pos, button: PointerButton::Primary } if b.contains(*pos) => {
                let now = Instant::now();
                let st = cx.state::<ViewerState>();
                let double = st.last_click.is_some_and(|t| now.duration_since(t).as_millis() < 400);
                st.last_click = if double { None } else { Some(now) };
                st.dragging = Some(*pos);
                if double {
                    // Between fitting the window and actual size, about the click.
                    let next = if self.view.scale.is_none() { View { scale: Some(1.0), ..self.view }.zoomed(1.0, from_centre(*pos), image, viewer) } else { View { scale: None, pan: Point::ZERO, ..self.view } };
                    cx.emit(Msg::View(next));
                }
                Status::Captured
            }
            Event::PointerMoved { pos } => {
                let zoomed = self.view.scale.is_some();
                if b.contains(*pos) && zoomed {
                    cx.set_cursor(CursorIcon::Grab);
                }
                let st = cx.state::<ViewerState>();
                if let Some(last) = st.dragging {
                    st.dragging = Some(*pos);
                    if zoomed {
                        cx.set_cursor(CursorIcon::Grabbing);
                        let pan = Point::new(self.view.pan.x + pos.x - last.x, self.view.pan.y + pos.y - last.y);
                        cx.emit(Msg::View(View { pan, ..self.view }));
                    }
                }
                Status::Ignored
            }
            Event::PointerReleased { button: PointerButton::Primary, .. } | Event::PointerLeft => {
                cx.state::<ViewerState>().dragging = None;
                Status::Ignored
            }
            _ => Status::Ignored,
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--snapshot") {
        snapshots(PathBuf::from(args.get(i + 1).cloned().unwrap_or_else(|| "target/snapshots".into())));
        return;
    }
    let path = args.first().map(PathBuf::from).map(|p| std::path::absolute(&p).unwrap_or(p));
    if let Some(p) = &path
        && !p.exists()
    {
        eprintln!("neo-photos: {} does not exist", p.display());
        std::process::exit(2);
    }
    if let Err(e) = neo::run_reactive(Photos::new(path)) {
        eprintln!("neo-photos: {e}");
        std::process::exit(1);
    }
}

/// A picture to show in screenshots and tests: hills under a sky.
fn sample(width: u32, height: u32) -> image::RgbaImage {
    image::RgbaImage::from_fn(width, height, |x, y| {
        let (u, v) = (x as f32 / width as f32, y as f32 / height as f32);
        let ridge = 0.55 + 0.12 * (u * 9.0).sin() + 0.05 * (u * 23.0).cos();
        let far = 0.45 + 0.08 * (u * 5.0 + 1.0).sin();
        let sun = ((u - 0.72).powi(2) + (v - 0.28).powi(2)).sqrt();
        let c = if v > ridge {
            [38.0 + 30.0 * (1.0 - v), 92.0 + 40.0 * (1.0 - v), 74.0]
        } else if v > far {
            [84.0, 120.0 + 30.0 * v, 150.0]
        } else if sun < 0.06 {
            [255.0, 236.0, 170.0]
        } else {
            [110.0 + 120.0 * v, 150.0 + 80.0 * v, 220.0 - 30.0 * v]
        };
        image::Rgba([c[0] as u8, c[1] as u8, c[2] as u8, 255])
    })
}

fn harness(app: Photos) -> neo::testing::ReactiveHarness<Photos> {
    neo::testing::reactive(app, Size::new(1040.0, 720.0)).expect("GPU")
}

/// Waits for the picture being read on its thread.
fn wait_for_picture(h: &mut neo::testing::ReactiveHarness<Photos>) {
    for _ in 0..100 {
        if h.app().handle().picture.sample().loading.is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        h.advance(std::time::Duration::from_millis(20));
    }
}

fn snapshots(dir: PathBuf) {
    std::fs::create_dir_all(&dir).expect("create snapshot dir");
    let pictures = std::env::temp_dir().join(format!("neo-photos-snapshot-{}", std::process::id()));
    std::fs::create_dir_all(&pictures).expect("create sample dir");
    for (name, w, h) in [("Hills at noon.png", 1600, 1000), ("Hills, tall.png", 900, 1400), ("Hills, wide.png", 2400, 900)] {
        sample(w, h).save(pictures.join(name)).expect("write sample");
    }
    for (name, scheme, zoomed) in [("photos-fit", neo_desktop::SchemePref::Light, false), ("photos-zoomed", neo_desktop::SchemePref::Dark, true)] {
        let mut app = Photos::new(Some(pictures.join("Hills at noon.png")));
        app.desktop.appearance.scheme = scheme;
        let mut h = harness(app);
        // Decoding happens on a thread; wait for its answer.
        wait_for_picture(&mut h);
        h.render(1.0);
        if zoomed {
            h.app_mut().send(Msg::Actual);
            h.app_mut().send(Msg::Turn(1));
        }
        let path = dir.join(format!("{name}.png"));
        h.save_png(&path, 1.0).expect("write png");
        println!("wrote {}", path.display());
    }
    let _ = std::fs::remove_dir_all(pictures);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NeoToolbox's Restart button. Photos holds nothing that a restart
    /// would lose, so it restarts at once.
    #[test]
    fn neotoolbox_can_ask_photos_to_restart() {
        use neo_desktop::control::Invocation;
        assert!(matches!(commands().resolve(&Invocation::new("photos.updates.restart")), Ok(Msg::Desktop(DesktopMsg::RestartNow))));
    }

    const IMAGE: Size = Size { w: 2000.0, h: 1000.0 };
    const VIEWER: Size = Size { w: 1000.0, h: 800.0 };

    #[test]
    fn every_command_without_arguments_resolves() {
        use neo_desktop::control::Invocation;
        let all = commands();
        for info in all.commands().filter(|i| i.args.is_empty()) {
            assert!(all.resolve(&Invocation::new(&info.name)).is_ok(), "{} does not resolve", info.name);
        }
    }

    #[test]
    fn open_takes_a_path_and_step_a_number() {
        use neo_desktop::control::Invocation;
        let all = commands();
        let run = |v: serde_json::Value| all.resolve(&Invocation::from_value(&v).unwrap());
        assert!(matches!(run(json!(["photos.open", "/tmp/a.png"])), Ok(Msg::Open(p)) if p == Path::new("/tmp/a.png")));
        assert!(matches!(run(json!(["photos.step", "-2"])), Ok(Msg::Step(-2))));
        assert!(run(json!("photos.open")).is_err(), "open needs a path");
    }

    #[test]
    fn every_command_says_its_types_and_what_it_does() {
        let all = commands();
        for info in all.commands() {
            assert!(info.params.is_some(), "{} has no types", info.name);
            assert!(info.effect.is_some(), "{} does not say what it does", info.name);
        }
        for event in all.events() {
            assert!(event.params.iter().all(|p| p.ty != neo_desktop::control::Type::Any), "{} has a field with no type", event.name);
        }
    }

    #[test]
    fn a_typed_command_refuses_a_bad_argument_with_a_reason() {
        use neo_desktop::control::Invocation;
        let all = commands();
        let run = |v: serde_json::Value| all.resolve(&Invocation::from_value(&v).unwrap());
        let why = run(json!(["photos.step", "1.5"])).expect_err("a step is a whole number");
        assert!(why.contains("argument 1 (n) should be a whole number"), "{why}");
        let why = run(json!(["photos.zoom", "big"])).expect_err("a zoom is a number");
        assert!(why.contains("argument 1 (factor) should be a number"), "{why}");
        let why = run(json!(["photos.open"])).expect_err("open needs a path");
        assert!(why.contains("needs a path as its argument 1 (path)"), "{why}");
    }

    #[test]
    fn the_showing_query_answers_with_the_picture_and_where_it_is_in_the_folder() {
        use neo_desktop::control::Invocation;
        let dir = std::env::temp_dir().join(format!("neo-photos-showing-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a.png", "b.png", "c.png"] {
            sample(12, 8).save_with_format(dir.join(name), image::ImageFormat::Png).unwrap();
        }
        let mut h = harness(Photos::new(Some(dir.join("b.png"))));
        wait_for_picture(&mut h);
        let ask = |h: &mut neo::testing::ReactiveHarness<Photos>| {
            let (m, answer) = h.app().handle().shared.control.with(|c| c.commands().resolve_asking(&Invocation::new("photos.showing"))).unwrap();
            h.app_mut().send(m);
            answer.expect("photos.showing is a query").wait()
        };
        assert_eq!(ask(&mut h), Ok(json!({ "path": dir.join("b.png"), "number": 2, "count": 3, "width": 12, "height": 8 })));
        // While the next is read, its size is not known yet.
        h.app_mut().send(Msg::Step(1));
        assert_eq!(ask(&mut h), Ok(json!({ "path": dir.join("c.png"), "number": 3, "count": 3 })));
        // With nothing to show, it says so.
        let mut h = harness(Photos::new(None));
        assert_eq!(ask(&mut h), Err("No picture is showing.".to_owned()));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn fits_without_magnifying() {
        assert_eq!(View::FIT.rect(IMAGE, VIEWER), Rect::new(0.0, 150.0, 1000.0, 500.0));
        // A small picture is shown at its own size, centred.
        assert_eq!(View::FIT.rect(Size::new(200.0, 100.0), VIEWER), Rect::new(400.0, 350.0, 200.0, 100.0));
        // Turned on its side, the height is what has to fit.
        let turned = View { turns: 1, ..View::FIT };
        assert_eq!(turned.rect(IMAGE, VIEWER), Rect::new(300.0, 0.0, 400.0, 800.0));
    }

    #[test]
    fn zooms_about_the_pointer() {
        // Zooming in about a point leaves that point of the picture in place.
        let about = Point::new(200.0, -100.0);
        let before = View::FIT.rect(IMAGE, VIEWER);
        let v = View::FIT.zoomed(2.0, about, IMAGE, VIEWER);
        assert_eq!(v.scale, Some(1.0));
        let after = v.rect(IMAGE, VIEWER);
        let at = Point::new(VIEWER.w * 0.5 + about.x, VIEWER.h * 0.5 + about.y);
        let (fx, fy) = ((at.x - before.x) / before.w, (at.y - before.y) / before.h);
        assert!(((at.x - after.x) / after.w - fx).abs() < 1e-4 && ((at.y - after.y) / after.h - fy).abs() < 1e-4);
        // Zooming back out returns to fitting, and never past the maximum in.
        assert_eq!(v.zoomed(0.4, Point::ZERO, IMAGE, VIEWER), View::FIT);
        assert_eq!(v.zoomed(1000.0, Point::ZERO, IMAGE, VIEWER).scale, Some(MAX_SCALE));
    }

    #[test]
    fn cannot_be_dragged_out_of_sight() {
        let v = View { scale: Some(1.0), pan: Point::new(5000.0, 5000.0), turns: 0 }.clamped(IMAGE, VIEWER);
        // 2000 wide in a 1000 viewer: half the overflow each way. 1000 tall in 800: 100.
        assert_eq!(v.pan, Point::new(500.0, 100.0));
        assert_eq!(View { pan: Point::new(40.0, 40.0), ..View::FIT }.clamped(IMAGE, VIEWER).pan, Point::ZERO, "a picture that fits stays centred");
    }

    /// A two-frame GIF, the first up 50 ms and the second 300 ms.
    fn gif(dir: &Path) -> PathBuf {
        use image::codecs::gif::GifEncoder;
        let path = dir.join("spin.gif");
        let mut encoder = GifEncoder::new(std::fs::File::create(&path).unwrap());
        for (shade, ms) in [(0u8, 50), (128, 300)] {
            encoder.encode_frame(image::Frame::from_parts(image::RgbaImage::from_pixel(6, 6, image::Rgba([shade, 0, 0, 255])), 0, 0, image::Delay::from_numer_denom_ms(ms, 1))).unwrap();
        }
        path
    }

    #[test]
    fn which_frame_shows_is_a_behavior_of_time_while_it_plays() {
        let dir = std::env::temp_dir().join(format!("neo-photos-play-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut h = harness(Photos::new(Some(gif(&dir))));
        wait_for_picture(&mut h);
        let (frame, clock) = (h.app().handle().frame.clone(), h.app().handle().clock.clone());
        let started = clock.sample().at;
        // Each frame stays up for its own delay, and the animation loops.
        assert_eq!(frame.sample_at(started + 0.01), 0);
        assert_eq!(frame.sample_at(started + 0.06), 1, "the first frame's own delay");
        assert_eq!(frame.sample_at(started + 0.34), 1);
        assert_eq!(frame.sample_at(started + 0.36), 0, "the animation loops");
        assert!(frame.moving(started), "playing: frames are drawn");
        // Paused, it holds the frame it was on, and asks for no frames.
        h.app_mut().send(Msg::PlayPause);
        let paused = clock.sample();
        assert!(!paused.playing);
        let held = frame.sample();
        assert_eq!(frame.sample_at(paused.at + 10.0), held);
        assert!(!frame.moving(paused.at + 10.0), "paused: no frames");
        // Played again, it goes on from where it was.
        h.app_mut().send(Msg::PlayPause);
        let again = clock.sample();
        assert!(again.playing && (again.elapsed - paused.elapsed).abs() < 1e-9);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn frames_follow_their_delays() {
        let delays = [0.05, 0.3];
        assert_eq!([0.0, 0.049, 0.05, 0.349, 0.35, 0.7].map(|t| frame_at(&delays, t)), [0, 0, 1, 1, 0, 0]);
        assert_eq!(frame_at(&[], 3.0), 0, "a still picture");
    }

    #[test]
    fn walks_the_folder_in_file_manager_order() {
        let dir = std::env::temp_dir().join(format!("neo-photos-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["shot10.png", "shot2.png", "Shot1.PNG", "notes.txt"] {
            sample(8, 8).save_with_format(dir.join(name), image::ImageFormat::Png).unwrap();
        }
        let app = Photos::new(Some(dir.join("shot2.png")));
        let names = |f: &Folder| f.files.iter().map(|f| f.file_name().unwrap().to_string_lossy().into_owned()).collect::<Vec<_>>();
        assert_eq!(names(&app.folder), ["Shot1.PNG", "shot2.png", "shot10.png"], "pictures only, in natural order");
        assert_eq!(app.folder.index, 1);
        let mut h = harness(app);
        wait_for_picture(&mut h);
        let folder = h.app().handle().folder.clone();
        assert_eq!(h.app().handle().picture.sample().current.map(|d| d.width), Some(8));
        h.app_mut().send(Msg::Step(1));
        assert_eq!(folder.sample().index, 2);
        assert_eq!(h.title(), "shot10.png — Photos");
        h.app_mut().send(Msg::Step(1));
        assert_eq!(folder.sample().index, 0, "stepping past the end wraps round");
        // Opening the folder itself starts at its first picture.
        assert_eq!(Photos::new(Some(dir.clone())).folder.index, 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn only_the_answer_waited_for_is_shown_and_said() {
        let dir = std::env::temp_dir().join(format!("neo-photos-answer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["a.png", "b.png"] {
            sample(8, 8).save_with_format(dir.join(name), image::ImageFormat::Png).unwrap();
        }
        let mut h = harness(Photos::new(Some(dir.join("a.png"))));
        wait_for_picture(&mut h);
        let (tx, rx) = std::sync::mpsc::channel();
        h.app().handle().shared.control.with(|c| c.watch(tx));
        let picture = h.app().handle().picture.clone();
        h.app_mut().send(Msg::Zoom(4.0));
        assert!(h.app().handle().view.sample().scale.is_some());
        // While b is read, a slow answer for a is dropped.
        h.app_mut().send(Msg::Step(1));
        assert_eq!(picture.sample().loading.as_deref(), Some(dir.join("b.png").as_path()));
        h.app_mut().send(Msg::Loaded(dir.join("a.png"), Err("late".into())));
        assert!(picture.sample().error.is_none() && picture.sample().loading.is_some());
        wait_for_picture(&mut h);
        // The answer for b fits it again, and is said to have happened.
        assert_eq!(h.app().handle().view.sample(), View::FIT);
        let said: Vec<String> = rx.try_iter().collect();
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(said[0].contains("photos.opened") && said[0].contains("b.png"), "{said:?}");
        h.app_mut().send(Msg::Open(dir.join("missing.png")));
        assert_eq!(picture.sample().current.map(|d| d.width), Some(8), "a path that is not there changes nothing but the status");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
