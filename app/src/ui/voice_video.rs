//! Video of the call and Go Live streams: the camera button, the pictures `dc-voice` decodes, and the life of a stream
//! (gateway ops 18 to 22 and the four `STREAM_*` dispatches, then the stream's own voice connection).
//!
//! Pictures are kept as the latest one per (user, source). The sink runs on decoder threads, stores and wakes a task on
//! the UI side, which converts the new picture on a worker and repaints when it is ready: every picture of a 60 fps
//! stream can be shown, as soon as it is decoded.

use super::Root;
use super::video_tiles::{Key, ShownSizes, Slots, render_image_fitted};
use crate::net::Request;
use dc_proto::op::Op;
use dc_voice::{
    RemoteFrame, StreamControls, StreamEvent, StreamSource, VideoSource,
    streams::{self, Dispatch, EndReason, Role, StreamKey, StreamStatus, StreamUpdate, Tracker},
};
use gpui::{Context, RenderImage};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// The body of the Camera Unavailable alert: the official text when no camera was found (`bhqSWl`), otherwise what
/// went wrong, so a camera which is listed but would not open is not reported as missing.
fn camera_failure_text(reason: &str) -> String {
    if reason == dc_media::camera::NOT_FOUND {
        dc_intl::tr("Uh oh, we can't detect any camera.").to_owned()
    } else {
        reason.to_owned()
    }
}

/// How often the picture task looks whether the call is still there when no picture wakes it.
///
/// It used to poll for pictures every 33 ms instead. gpui's timers on Windows run on thread-pool timers at the 15.6 ms
/// system tick, so that poll came every 47 ms: about 21 repaints a second, unevenly spaced, whatever the stream sent.
const IDLE_CHECK: Duration = Duration::from_millis(250);
/// A capture-only stream (the harness's `stream start`) ends by itself after this long.
#[cfg(feature = "capture")]
const HARNESS_STREAM_LIMIT: Duration = Duration::from_secs(10);
/// The lowest settings of the synthetic source: a 320 x 180 pattern at 5 frames a second.
#[cfg(feature = "capture")]
const HARNESS_SOURCE: (u32, u32, u32, u32) = (320, 180, 5, 150_000);

/// `<width>x<height>@<fps>:<seconds>`, each within what a share may be.
#[cfg(feature = "capture")]
fn synthetic_spec(text: &str) -> Option<(u32, u32, u32, u64)> {
    let (size, rest) = text.split_once('@')?;
    let (width, height) = size.split_once('x')?;
    let (fps, seconds) = rest.split_once(':')?;
    let (width, height) = (width.parse::<u32>().ok()?, height.parse::<u32>().ok()?);
    let (fps, seconds) = (fps.parse::<u32>().ok()?, seconds.parse::<u64>().ok()?);
    ((160..=3840).contains(&width)
        && (90..=2160).contains(&height)
        && (1..=60).contains(&fps)
        && (1..=120).contains(&seconds))
    .then_some((width, height, fps, seconds))
}

/// A source's latest picture: its sequence number, the picture and the colour its stream declares.
type Latest = (u64, Arc<dc_media::Picture>, dc_media::Colour);

/// The latest picture of every source, written by decoder threads, with a sequence number per picture.
#[derive(Default)]
pub(super) struct Frames {
    latest: Mutex<HashMap<Key, Latest>>,
    dirty: AtomicBool,
    seen: AtomicU64,
    /// Wakes the picture task. A wake with nobody waiting is kept for the next wait, so none is lost.
    wake: tokio::sync::Notify,
}

impl Frames {
    fn store(&self, frame: RemoteFrame) {
        let seq = self.seen.fetch_add(1, Ordering::Relaxed) + 1;
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                (frame.user, frame.source),
                (seq, Arc::new(frame.picture), frame.colour),
            );
        if !self.dirty.swap(true, Ordering::AcqRel) {
            self.wake.notify_one();
        }
    }

    /// Until a picture arrives or `idle` ends, whichever is first.
    async fn arrival(&self, idle: impl std::future::Future<Output = ()>) {
        let mut woken = std::pin::pin!(self.wake.notified());
        let mut idle = std::pin::pin!(idle);
        std::future::poll_fn(|cx| {
            if woken.as_mut().poll(cx).is_ready() || idle.as_mut().poll(cx).is_ready() {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
    }

    /// The size of the latest picture of a source.
    fn size_of(&self, key: &Key) -> Option<(u32, u32)> {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map(|(_, picture, _)| (picture.width, picture.height))
    }

    /// Wakes the picture task as a new picture would.
    fn poke(&self) {
        if !self.dirty.swap(true, Ordering::AcqRel) {
            self.wake.notify_one();
        }
    }

    /// A picture arrived since the last call.
    fn take_dirty(&self) -> bool {
        self.dirty.swap(false, Ordering::AcqRel)
    }

    fn clear(&self) {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        if !self.dirty.swap(true, Ordering::AcqRel) {
            self.wake.notify_one();
        }
    }

    /// The pictures `slots` has no image of yet, newest only, except those of sources `paused` holds; each is marked
    /// as converting.
    fn pending(
        &self,
        slots: &mut Slots<Arc<RenderImage>>,
        paused: impl Fn(&Key) -> bool,
    ) -> Vec<(Key, u64, Arc<dc_media::Picture>, dc_media::Colour)> {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(key, (seq, ..))| !paused(key) && slots.wanted(**key, *seq))
            .map(|(key, (seq, picture, colour))| (*key, *seq, picture.clone(), *colour))
            .collect()
    }

    /// Forgets the pictures of sources `keep` rejects (a camera that went off must not flash its last picture).
    fn retain(&self, keep: impl Fn(&Key) -> bool) {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|key, _| keep(key));
    }

    /// The picture a tile paints.
    #[cfg(test)]
    fn latest(&self, user: u64, source: VideoSource) -> Option<Arc<dc_media::Picture>> {
        self.latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(user, source))
            .map(|(_, picture, _)| picture.clone())
    }
}

/// `allowMultiple` of `watchStream`: asked for, or two streams of others are watched already.
fn allows_multiple(forced: bool, others_watched: usize) -> bool {
    forced || others_watched >= 2
}

/// One stream this client sends or watches.
struct Live {
    generation: u64,
    tracker: Tracker,
    controls: StreamControls,
    /// What a sender captures; kept so that a stream moved to another server captures again.
    source: Option<StreamSource>,
    /// A connection was started: a later join replaces it.
    connected: bool,
    /// The delay before a lost connection is tried again (module 921747 `tK`: 1 to 10 seconds).
    retry: dc_gateway::backoff::Backoff,
    last: StreamUpdate,
    /// What the picker chose, for the panel row and the tile's badge.
    started: Option<Started>,
    /// What a watched stream says it sends at most (`StreamEvent::Quality`).
    remote_quality: Option<(Option<u32>, u32)>,
    /// Module 773262: DAVE MLS stream epoch authenticator (`StreamEvent::Live { privacy_code }`).
    privacy_code: Option<String>,
}

static STREAM_GENERATION: AtomicU64 = AtomicU64::new(0);

/// `tK()` of module 921747: `new Backoff(1e3, 1e4)`, the reconnect delay of an RTC connection.
fn stream_backoff() -> dc_gateway::backoff::Backoff {
    dc_gateway::backoff::Backoff::new(Duration::from_secs(1), Duration::from_secs(10))
}

/// What a stream we send was started with.
#[derive(Clone, Debug)]
pub(super) struct Started {
    pub name: String,
    pub info: dc_media::screen::Source,
    pub quality: (dc_media::screen::Resolution, u32),
    pub icon: Option<Arc<RenderImage>>,
}

/// What the call view needs of a stream: its state and, for ours, what it was started with.
#[derive(Clone, Debug)]
pub(super) struct StreamInfo {
    pub role: Role,
    /// The text of the quality pill (`720P 30FPS`, `SOURCE 60FPS`): what we send, or what the watched stream says.
    pub label: Option<String>,
    pub name: Option<String>,
    pub icon: Option<Arc<RenderImage>>,
    /// Who watches the stream (`getViewerIds`).
    pub viewer_ids: Vec<u64>,
}

struct PendingRestart {
    key: StreamKey,
    source: StreamSource,
    started: Started,
    focus: Option<(u64, super::video_tiles::TileKind)>,
}

#[derive(Default)]
pub(super) struct Video {
    frames: Arc<Frames>,
    /// The gpui image of every source's latest picture.
    pub(super) images: Slots<Arc<RenderImage>>,
    /// Where the views drew each source lately, so a picture is uploaded no larger than they need.
    pub(super) shown: std::cell::RefCell<ShownSizes>,
    /// The main window's device pixels per logical pixel, as of its last frame.
    pub(super) scale: std::cell::Cell<f32>,
    /// Sources a view now draws larger than their image was made for: their latest picture is converted again.
    regrow: std::cell::RefCell<std::collections::HashSet<Key>>,
    pumping: bool,
    streams: HashMap<StreamKey, Live>,
    /// Owners whose streams we started watching in this call, kept across server-side `STREAM_DELETE`
    /// ordering races until `VOICE_STATE_UPDATE` confirms the stream ended.
    watched_owners: std::collections::HashSet<u64>,
    /// Owners whose stream this account stopped watching by hand: a DM call does not watch them again on its own
    /// until they stop streaming.
    unwatched_by_hand: std::collections::HashSet<u64>,
    /// A stream asked to be watched before this account's voice state of the call arrived (Watch Stream from
    /// outside the call): the owner and whether several were asked for. Sent once the state is there.
    pending_watch: Option<(u64, bool)>,
    /// Own stream queued to restart after Change Stream / Stream Quality / Share Stream Audio once `STREAM_DELETE`
    /// completes (or the short fallback timer fires).
    pending_restart: Option<PendingRestart>,
    /// The focused stream we watched, which its owner ended: `ApplicationStreamingStore` keeps it `ENDED` (module
    /// 616356 closes every other ended stream at once), and its tile says "This stream has ended." (module 566331)
    /// until Close Stream.
    pub(super) ended_focus: Option<StreamKey>,
    /// `ended_focus` failed instead of ending (`FAILED`): its tile is module 768088, kept while its owner still
    /// streams.
    pub(super) ended_failed: bool,
    /// Native main window handle (HWND as usize on Windows), cached for cheap occlusion/minimize checks so a
    /// backgrounded fullscreen stream does not keep uploading 15 MB textures and hammering `Present()` during Alt-Tab.
    main_hwnd: usize,
    /// Video conversion was skipped on the last check because the window was minimized/occluded or preview paused.
    was_paused: bool,
    /// Previous `window.is_window_active()` value so returning focus immediately paints the latest decoded picture.
    last_window_active: bool,
}

impl Video {
    /// The owners of the streams this client sends or watches (plus any recently ended server-side).
    pub(super) fn held_owners(&self) -> Vec<u64> {
        let mut owners: Vec<u64> = self.streams.keys().map(|key| key.owner()).collect();
        for owner in &self.watched_owners {
            if !owners.contains(owner) {
                owners.push(*owner);
            }
        }
        owners
    }

    pub(super) fn prune_watched_owners(&mut self, active_streamers: &[u64]) {
        self.watched_owners.retain(|owner| {
            active_streamers.contains(owner) || self.streams.keys().any(|k| k.owner() == *owner)
        });
    }

    pub(super) fn clear_watched_owners(&mut self) {
        self.watched_owners.clear();
    }

    pub(super) fn sending_stream_key(&self) -> Option<StreamKey> {
        self.streams
            .iter()
            .find(|(_, live)| live.last.role == Role::Send)
            .map(|(key, _)| *key)
    }

    /// `describe` for capture logs: pictures received so far and the streams with their status.
    #[cfg(feature = "capture")]
    pub(super) fn describe(&self) -> String {
        let mut streams: Vec<String> = self
            .streams
            .values()
            .map(|live| {
                format!(
                    "{:?}/{:?}/viewers={}",
                    live.last.role, live.last.status, live.last.viewers
                )
            })
            .collect();
        streams.sort();
        format!(
            "frames={} streams=[{}]",
            self.frames.seen.load(Ordering::Relaxed),
            streams.join(",")
        )
    }
}

/// `pauseSelfStreamPreviewWhenUnfocused` of `UnsyncedUserSettingsStore` (module 964404): on until switched off.
pub(super) fn pause_own_preview_unfocused() -> bool {
    crate::storage::get("UnsyncedUserSettingsStore")
        .and_then(|store| store.get("pauseSelfStreamPreviewWhenUnfocused")?.as_bool())
        .unwrap_or(true)
}

/// Harness only: frames of what an unfocused client draws.
#[cfg(feature = "capture")]
pub(super) static FAKE_UNFOCUSED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Whether no window of the client has the focus.
pub(super) fn client_unfocused(cx: &gpui::App) -> bool {
    #[cfg(feature = "capture")]
    if FAKE_UNFOCUSED.load(std::sync::atomic::Ordering::Relaxed) {
        return true;
    }
    cx.active_window().is_none()
}

/// Pure geometry check: whether `cover` hides at least 90% of `target`'s area.
fn rect_substantially_covers(target: (i32, i32, i32, i32), cover: (i32, i32, i32, i32)) -> bool {
    let tw = i64::from(target.2 - target.0);
    let th = i64::from(target.3 - target.1);
    if tw <= 0 || th <= 0 {
        return false;
    }
    let iw = i64::from(target.2.min(cover.2) - target.0.max(cover.0)).max(0);
    let ih = i64::from(target.3.min(cover.3) - target.1.max(cover.1)).max(0);
    iw * ih * 10 >= tw * th * 9
}

/// On Windows, returns `true` when the main window (`hwnd`) is minimized or behind another foreground window on the
/// same monitor (e.g. Alt-Tabbing away from a fullscreen call or switching to a maximized app/game). Multi-monitor
/// setups keep playing when the foreground window is on a different monitor.
#[cfg(windows)]
#[allow(unsafe_code)]
fn main_window_video_occluded(hwnd_raw: usize, fullscreen: bool) -> bool {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
    #[cfg(not(feature = "capture"))]
    use windows::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowRect, IsIconic, IsZoomed,
    };

    if hwnd_raw == 0 {
        return false;
    }
    let hwnd = HWND(hwnd_raw as *mut _);
    // SAFETY: read-only Win32 window queries on the main window handle.
    unsafe {
        if IsIconic(hwnd).as_bool() {
            return true;
        }
        // Headless capture tests render into a hidden window; only treat hidden as occluded in real builds.
        #[cfg(not(feature = "capture"))]
        if !IsWindowVisible(hwnd).as_bool() {
            return true;
        }
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg == hwnd {
            return false;
        }
        let same_monitor = MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST)
            == MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !same_monitor {
            return false;
        }
        // In fullscreen mode on the same monitor, any other foreground window (Alt-Tab switcher, game, or app)
        // means the user switched away from the fullscreen stream; stop hammering D3D11 Present() immediately.
        if fullscreen || IsZoomed(fg).as_bool() {
            return true;
        }
        let (mut our_rc, mut fg_rc) = (RECT::default(), RECT::default());
        if GetWindowRect(hwnd, &mut our_rc).is_ok() && GetWindowRect(fg, &mut fg_rc).is_ok() {
            return rect_substantially_covers(
                (our_rc.left, our_rc.top, our_rc.right, our_rc.bottom),
                (fg_rc.left, fg_rc.top, fg_rc.right, fg_rc.bottom),
            );
        }
        false
    }
}

#[cfg(not(windows))]
fn main_window_video_occluded(_hwnd_raw: usize, _fullscreen: bool) -> bool {
    false
}

#[cfg(windows)]
fn raw_hwnd_of(window: &gpui::Window) -> usize {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match HasWindowHandle::window_handle(window)
        .ok()
        .map(|h| h.as_raw())
    {
        Some(RawWindowHandle::Win32(handle)) => handle.hwnd.get() as usize,
        _ => 0,
    }
}

#[cfg(not(windows))]
fn raw_hwnd_of(_window: &gpui::Window) -> usize {
    0
}

pub(super) fn set_pause_own_preview_unfocused(on: bool) {
    let mut store = crate::storage::get("UnsyncedUserSettingsStore")
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    store["pauseSelfStreamPreviewWhenUnfocused"] = serde_json::json!(on);
    crate::storage::set("UnsyncedUserSettingsStore", store);
}

impl Root {
    /// Records the main window's native handle (once) and wakes paused video conversion as soon as focus returns.
    pub(super) fn video_note_window(&mut self, window: &gpui::Window, cx: &mut Context<Self>) {
        if self.video.main_hwnd == 0 {
            self.video.main_hwnd = raw_hwnd_of(window);
        }
        let active = window.is_window_active();
        let regained = active && !self.video.last_window_active;
        self.video.last_window_active = active;
        if regained && self.call.is_some() && self.video.was_paused {
            self.video_convert(cx);
        }
    }

    /// A call was created: pictures of it go to the store, and the repaint task runs while the call lasts.
    pub(super) fn video_call_started(&mut self, cx: &mut Context<Self>) {
        if self.call.is_none() {
            return;
        }
        let frames = self.video.frames.clone();
        frames.clear();
        self.video_release(cx);
        let Some(call) = &self.call else {
            return;
        };
        call.controls
            .set_video_sink(Some(Arc::new(move |frame| frames.store(frame))));
        self.apply_stream_attenuation();
        if self.video.pumping {
            return;
        }
        self.video.pumping = true;
        let frames = self.video.frames.clone();
        cx.spawn(async move |this, cx| {
            loop {
                frames
                    .arrival(cx.background_executor().timer(IDLE_CHECK))
                    .await;
                let alive = this.update(cx, |root, cx| {
                    if root.call.is_none() {
                        root.video.pumping = false;
                        root.video.frames.clear();
                        root.video_release(cx);
                        return false;
                    }
                    if root.video.frames.take_dirty() || root.video.was_paused {
                        root.video_convert(cx);
                    }
                    true
                });
                if !alive.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Whether the picture of a source can still be on a tile: a camera is on in the call's voice states (ours by
    /// `Event::VideoState`), a stream is one we send or watch.
    fn video_source_live(&self, key: &Key) -> bool {
        let Some(call) = &self.call else {
            return false;
        };
        let (user, source) = *key;
        match source {
            VideoSource::Camera => {
                if self
                    .stores
                    .current_user
                    .as_ref()
                    .is_some_and(|me| me.id == user)
                {
                    call.camera
                } else {
                    self.stores
                        .voice_members(call.guild, call.channel)
                        .iter()
                        .any(|state| state.user_id == user && state.self_video)
                }
            }
            VideoSource::Stream(owner) => self.video.streams.keys().any(|key| key.owner() == owner),
        }
    }

    /// Starts the conversion of every picture that has no image yet, each on a worker, and releases the images of
    /// sources that are gone.
    pub(super) fn video_convert(&mut self, cx: &mut Context<Self>) {
        let keep: Vec<Key> = self
            .video
            .frames
            .latest
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect();
        let gone: Vec<Key> = keep
            .into_iter()
            .filter(|key| !self.video_source_live(key))
            .collect();
        if !gone.is_empty() {
            self.video.frames.retain(|key| !gone.contains(key));
            for image in self.video.images.retain(|key| !gone.contains(key)) {
                cx.drop_image(image, None);
            }
            cx.notify();
        }
        // The sharer's own tile holds its picture while no window of the client is focused
        // (`pauseSelfStreamPreviewWhenUnfocused`, on unless the user turns it off: module 964404; module 555148 pauses
        // the self stream's video then). Additionally, when the main window is minimized or covered by another
        // foreground window on the same monitor (e.g. Alt-Tabbing out of a fullscreen call) and no popout window is
        // open, pause all tile conversions/uploads so we stop allocating/uploading 15 MB textures and calling
        // `Present()` behind the foreground app.
        let me = self.stores.current_user.as_ref().map(|me| me.id);
        let client_inactive = client_unfocused(cx);
        let pause_own = client_inactive && pause_own_preview_unfocused();
        let pause_all = client_inactive
            && !self.call_popped_out()
            && main_window_video_occluded(self.video.main_hwnd, self.vv.fullscreen);
        self.video.was_paused = pause_all || pause_own;
        let paused = |key: &Key| {
            pause_all || (pause_own && Some(key.0) == me && key.1 == VideoSource::Stream(key.0))
        };
        for key in self.video.regrow.take() {
            self.video.images.redo(&key);
        }
        let now = std::time::Instant::now();
        for (key, seq, picture, colour) in self.video.frames.pending(&mut self.video.images, paused)
        {
            let fit = self
                .video
                .shown
                .borrow()
                .fit(&key, picture.width, picture.height, now);
            cx.spawn(async move |this, cx| {
                let image = cx
                    .background_executor()
                    .spawn(async move { render_image_fitted(&picture, fit, colour) })
                    .await;
                let _ = this.update(cx, |root, cx| {
                    let had_image = image.is_some();
                    if let Some(old) = root.video.images.finish(key, seq, image) {
                        cx.drop_image(old, None);
                    }
                    // A newer picture that came during the conversion goes next, without waiting for another one.
                    root.video_convert(cx);
                    if had_image {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    /// A view draws `key`'s picture this frame: `shown` in logical pixels of the main window, scaled to device pixels.
    /// A popped-out call is another window, whose scale is not known here: its pictures stay whole. When the view
    /// now needs more pixels than the shown image has (the tile grew, the stream was zoomed or focused), the latest
    /// picture is converted again at once rather than with the next one, which a paused stream never sends.
    pub(super) fn video_shown(&self, key: Key, shown: super::video_tiles::Shown) {
        use super::video_tiles::Shown;
        let scale = self.video.scale.get().max(1.);
        let shown = match shown {
            _ if self.call_popped_out() => Shown::Whole,
            Shown::Contain(w, h) => Shown::Contain(w * scale, h * scale),
            Shown::Whole => Shown::Whole,
        };
        let now = std::time::Instant::now();
        let mut sizes = self.video.shown.borrow_mut();
        sizes.note(key, shown, now);
        let (Some((width, height)), Some(image)) = (
            self.video.frames.size_of(&key),
            self.video.images.image(&key),
        ) else {
            return;
        };
        let wanted = sizes
            .fit(&key, width, height, now)
            .unwrap_or((width, height));
        let has = image.size(0);
        // A pixel or two of rounding is not a size change.
        if (has.width.0 as u32) + 2 < wanted.0 && (has.height.0 as u32) + 2 < wanted.1 {
            drop(sizes);
            if self.video.regrow.borrow_mut().insert(key) {
                self.video.frames.poke();
            }
        }
    }

    /// Every image goes back to gpui (the call ended).
    pub(super) fn video_release(&mut self, cx: &mut Context<Self>) {
        for image in self.video.images.clear() {
            cx.drop_image(image, None);
        }
    }

    /// The camera button of the panel and the bar: turns our camera on with the chosen device (`audio.video_device`,
    /// else the first one; an empty id lets the call pick the default), or off.
    pub(super) fn voice_camera_clicked(&mut self, cx: &mut Context<Self>) {
        let turning_on = self
            .call
            .as_ref()
            .is_some_and(|call| !call.controls.camera_wanted());
        if turning_on && self.always_preview_video() {
            // "Always preview video": the modal opens first; its Turn On Camera calls `voice_camera_start`.
            self.open_camera_preview(cx);
            return;
        }
        self.voice_camera_toggle(cx);
    }

    /// Turns our camera on (the preview modal's Turn On Camera).
    pub(in crate::ui) fn voice_camera_start(&mut self, cx: &mut Context<Self>) {
        if self
            .call
            .as_ref()
            .is_some_and(|call| !call.controls.camera_wanted())
        {
            self.voice_camera_toggle(cx);
        }
    }

    pub(super) fn voice_camera_toggle(&mut self, cx: &mut Context<Self>) {
        // The Test Video camera and the call's camera never share the device.
        self.camera_test_stop(cx);
        // The stored Video Background is on the engine before the camera opens.
        self.video_background_restore(cx);
        let Some(call) = &self.call else {
            return;
        };
        let controls = &call.controls;
        if controls.camera_wanted() {
            controls.set_camera(None);
        } else {
            let devices = dc_voice::camera_devices();
            let device = super::settings::voice_camera::chosen(&devices).unwrap_or_default();
            controls.set_camera(Some(device));
        }
        cx.notify();
    }

    /// `Event::VideoState` and `Event::CameraFailed`; true when the event was one of them.
    pub(super) fn on_video_event(&mut self, event: &dc_voice::Event) -> bool {
        match event {
            dc_voice::Event::VideoState { camera } => {
                info!(camera, "camera state");
                let background = self.stores.video_background().is_some();
                if let Some(call) = self.call.as_mut() {
                    let was = call.camera;
                    call.camera = *camera;
                    // `T` of VideoBackgroundStore (module 912630): video on in the channel with a background set.
                    call.used_background |= *camera && background;
                    if was != *camera {
                        crate::sounds::play_event(if *camera { "camera_on" } else { "camera_off" });
                    }
                    let (guild, channel) = (call.guild, call.channel);
                    self.send_voice_state(guild, Some(channel));
                }
                true
            }
            dc_voice::Event::CameraFailed { reason } => {
                debug!(%reason, "camera failed");
                warn!("camera failed: {reason}");
                self.camera_error = Some(camera_failure_text(reason));
                true
            }
            _ => false,
        }
    }

    fn stream_previews_on(&self) -> bool {
        match self.setting_choices.get("streaming_show_stream_previews") {
            Some(super::settings::Choice::On(on)) => *on,
            _ => crate::storage::get("audio.stream_previews")
                .and_then(|value| value.as_bool())
                .unwrap_or(true),
        }
    }

    /// Show Stream Previews changed: the stream we send follows at once.
    pub(super) fn stream_apply_previews(&self, on: bool) {
        for live in self.video.streams.values() {
            if live.last.role == Role::Send {
                live.controls.set_previews(on);
            }
        }
    }

    /// Our user id and the voice session id of the call, which a stream connection reuses.
    pub(super) fn stream_identity(&self) -> Option<(u64, String)> {
        let me = self.stores.current_user.as_ref()?.id;
        let call = self.call.as_ref()?;
        // The voice state must be this connection's own: the account may be in the call from another device, and a
        // stream asked for with that device's session is refused.
        let own = self.stores.session_id.as_deref();
        let session = self
            .stores
            .voice_members(call.guild, call.channel)
            .into_iter()
            .find(|state| state.user_id == me && own.is_none_or(|own| own == state.session_id))?
            .session_id
            .clone();
        Some((me, session))
    }

    /// Whether we are sending a stream (`getCurrentUserActiveStream() != null`).
    pub(in crate::ui) fn own_stream_active(&self) -> bool {
        self.video
            .streams
            .values()
            .any(|live| live.last.role == Role::Send)
    }

    /// Whether anyone but us is in the call's channel.
    #[cfg(feature = "capture")]
    fn others_present(&self) -> bool {
        let (Some(me), Some(call)) = (self.stores.current_user.as_ref(), self.call.as_ref()) else {
            return true;
        };
        self.stores
            .voice_members(call.guild, call.channel)
            .iter()
            .any(|state| state.user_id != me.id)
    }

    /// Go Live from `source`: op 18, then the dispatches lead to the stream connection.
    pub(super) fn stream_start(
        &mut self,
        source: StreamSource,
        started: Started,
        cx: &mut Context<Self>,
    ) {
        let Some((me, session)) = self.stream_identity() else {
            return;
        };
        let Some(call) = &self.call else {
            return;
        };
        let (guild, channel) = (call.guild, call.channel);
        let guild = (guild != 0).then_some(guild);
        self.clips_stream_starting(&started.name, started.info.id);
        let key = match guild {
            Some(guild) => StreamKey::Guild {
                guild,
                channel,
                owner: me,
            },
            None => StreamKey::Call { channel, owner: me },
        };
        if self.video.streams.contains_key(&key) {
            return;
        }
        let generation = STREAM_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
        let controls = StreamControls::new();
        controls.set_previews(self.stream_previews_on());
        let tracker = Tracker::new(key, Role::Send, me, session, Instant::now());
        let last = tracker.current();
        self.video.streams.insert(
            key,
            Live {
                generation,
                tracker,
                controls,
                source: Some(source),
                connected: false,
                retry: stream_backoff(),
                last,
                started: Some(started),
                remote_quality: None,
                privacy_code: None,
            },
        );
        info!("stream: create");
        let _ = self.requests.send(Request::StreamOp {
            op: Op::StreamCreate,
            data: streams::create(guild, channel, None),
        });
        self.stream_watchdog(key, generation, cx);
        self.streamer_mode_on_stream(true);
        cx.notify();
    }

    /// Stops our running stream and queues the replacement to start once `STREAM_DELETE` lands (so op 18 and local
    /// events never collide under the same `StreamKey`).
    pub(super) fn stream_restart(
        &mut self,
        source: StreamSource,
        started: Started,
        focus: Option<(u64, super::video_tiles::TileKind)>,
        cx: &mut Context<Self>,
    ) {
        let own = self
            .video
            .streams
            .iter()
            .find(|(_, live)| live.last.role == Role::Send)
            .map(|(key, _)| *key);
        let Some(key) = own else {
            self.stream_start(source, started, cx);
            self.vv.focus.tile = focus;
            return;
        };
        self.stream_stop_key(key, cx);
        self.video.pending_restart = Some(PendingRestart {
            key,
            source,
            started,
            focus,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(500))
                .await;
            let _ = this.update(cx, |root, cx| {
                if root
                    .video
                    .pending_restart
                    .as_ref()
                    .is_some_and(|pending| pending.key == key)
                    && let Some(PendingRestart {
                        source,
                        started,
                        focus,
                        ..
                    }) = root.video.pending_restart.take()
                {
                    root.stream_start(source, started, cx);
                    root.vv.focus.tile = focus;
                }
            });
        })
        .detach();
    }

    /// The harness's `voice` steps. They only ever name the fixture guild's General voice channel, so a script cannot
    /// join anything else: `voice join`, `voice leave`, `voice state`.
    #[cfg(feature = "capture")]
    pub(crate) fn script_voice(&mut self, words: &[&str], cx: &mut Context<Self>) -> String {
        const FIXTURE_GUILD: u64 = 1_568_692_564_637_524_109;
        const FIXTURE_VOICE: u64 = 1_568_692_565_136_375_901;
        match words {
            ["pending-watch"] => format!("pending watch {:?}; call {:?}",self.video.pending_watch,self.call.as_ref().map(|call|(call.guild,call.channel))),
            // "Show Non-Video Participants" of the call's More menu, as its row sets it.
            ["non-video", value @ ("on" | "off")] => {
                super::voice_view::set_call_setting(super::voice_view::SHOW_NON_VIDEO, *value == "on");
                cx.notify();
                format!("show non-video participants={value}")
            }
            // The Start the Stage modal of a Stage channel, as its moderator opens it (module 128347).
            ["start-stage", id] => match id.parse::<u64>() {
                Ok(channel) => {
                    self.open_start_stage(channel, cx);
                    format!("start stage {channel}: open={}", self.start_stage.is_some())
                }
                Err(_) => "usage: voice start-stage <channel>".to_owned(),
            },
            ["start-stage-list"] => format!(
                "start stage blocked list open={:?}",
                self.start_stage.as_ref().map(|open| open.blocked_list_open())
            ),
            // A channel joined by id, through the same questions a click on its row asks (a Stage injected with `gw`
            // in an inert run: the voice state is refused, so the call only exists here).
            ["join-channel", id] => match id.parse::<u64>().ok().and_then(|id| {
                self.guild_of_channel(id).map(|guild| (guild, id))
            }) {
                Some((guild, channel)) => {
                    self.request_join_voice(guild, channel, cx);
                    format!("join {channel}: alert {:?}", self.voice_alert)
                }
                None => "no such channel".to_owned(),
            },
            // Our own voice state in a channel, as the gateway would send it after a join (`speaker` or `audience`,
            // a Stage's `suppress`; `invited`: a moderator's invitation to speak, unsuppressed with the hand still
            // up), fed to the stores only.
            ["self-in", id, role @ ("speaker" | "audience" | "invited")] => {
                let (Some(channel), Some(me)) = (
                    id.parse::<u64>().ok(),
                    self.stores.current_user.as_ref().map(|me| me.id),
                ) else {
                    return "no channel or user".to_owned();
                };
                let Some(guild) = self.guild_of_channel(channel) else {
                    return "no such channel".to_owned();
                };
                let session = self.stores.session_id.clone().unwrap_or_default();
                self.update(
                    crate::net::Update::Dispatch {
                        name: "VOICE_STATE_UPDATE".to_owned(),
                        data: serde_json::json!({
                            "guild_id": guild.to_string(),
                            "channel_id": channel.to_string(),
                            "user_id": me.to_string(),
                            "session_id": session,
                            "suppress": *role == "audience",
                            "request_to_speak_timestamp": if *role == "invited" {
                                serde_json::json!("2026-11-18T04:00:00.000000+00:00")
                            } else {
                                serde_json::Value::Null
                            },
                        }),
                    },
                    cx,
                );
                format!("in {channel} as {role}")
            }
            // The Stage view's leave button.
            ["leave-stage"] => match self.call.as_ref().map(|call| (call.guild, call.channel)) {
                Some((guild, channel)) => {
                    self.leave_stage_or_ask(guild, channel, cx);
                    format!("leave: alert {:?}", self.voice_alert)
                }
                None => "not in a call".to_owned(),
            },
            // "Show My Screen Share" of the call's More menu, off or on, for the call's channel.
            ["own-stream-hidden", value @ ("on" | "off")] => match self.call.as_ref().map(|call| call.channel) {
                Some(channel) => {
                    super::call_menus::set_own_stream_hidden(channel, *value == "on");
                    cx.notify();
                    format!("own stream hidden={value}")
                }
                None => "not in a call".to_owned(),
            },
            // Streamer Mode with Hide Personal Information, as their switches set them, on this run's storage.
            ["streamer", "on"] => {
                let me = self.stores.current_user.as_ref().map(|me| me.id);
                crate::notifications::set_switch("streaming_enable_streamer_mode", true, me);
                crate::notifications::set_switch("streamer_mode_hide_personal_information", true, me);
                cx.notify();
                format!("streamer mode on, hides personal information={}", self.streamer_hides_personal())
            }
            // The Stage's Requests to Speak sidebar, as its header toggle opens it.
            ["stage-requests", "open"] => {
                self.stage_requests_open = true;
                self.request_stage_requests_art();
                cx.notify();
                "stage requests open".to_owned()
            }
            ["participants", "open"] => {
                self.vv.participants_open = true;
                cx.notify();
                "participants popout open".to_owned()
            }
            ["ptt-mode", value @ ("on" | "off")] => {
                if self.kb_push_to_talk() != (*value == "on") {
                    self.kb_toggle_voice_mode();
                }
                cx.notify();
                format!("push-to-talk mode={}", self.kb_push_to_talk())
            }
            ["ptt-event", value @ ("on" | "off")] => {
                dc_voice::prefs().processing.set_push_to_talk_held(*value == "on");
                self.ptt_held_changed(*value == "on");
                cx.notify();
                format!(
                    "ptt={} engine={}",
                    self.ptt_down,
                    dc_voice::prefs().processing.push_to_talk_held()
                )
            }
            ["speaking", "self", value @ ("on" | "off")] => {
                let Some(user_id) = self.stores.current_user.as_ref().map(|user| user.id) else {
                    return "no current user".to_owned();
                };
                if *value == "on" {
                    self.speaking.insert(user_id);
                } else {
                    self.speaking.remove(&user_id);
                }
                cx.notify();
                format!(
                    "local speaking={} mute={} deaf={}",
                    value, self.self_mute, self.self_deaf
                )
            }
            ["join"] => {
                self.join_voice(FIXTURE_GUILD, FIXTURE_VOICE, cx);
                "joining the fixture voice channel".to_owned()
            }
            ["leave"] => {
                self.leave_voice(cx);
                "left".to_owned()
            }
            // Before a live join: the microphone stays closed.
            ["mute"] => {
                if !self.self_mute {
                    self.toggle_self_mute(cx);
                }
                format!("self mute {}", self.self_mute)
            }
            ["state"] => match &self.call {
                Some(call) => format!(
                    "in call, connected {}, others present {}",
                    call.connected,
                    self.others_present()
                ),
                None => "not in a call".to_owned(),
            },
            ["engine"] => dc_voice::prefs().engine_report(),
            ["status", rest @ ..] => self.script_voice_status(rest),
            _ => "usage: voice join | voice leave | voice state | voice engine | voice status <text|clear>"
                .to_owned(),
        }
    }

    /// Capture only: a stream shown as live without a connection, ours (`watch` false) or the test person's that this
    /// client watches. Nothing is sent.
    #[cfg(feature = "capture")]
    pub(crate) fn fake_stream(
        &mut self,
        owner: u64,
        watch: bool,
        picture_size: (u32, u32),
        cx: &mut Context<Self>,
    ) -> &'static str {
        let Some((me, session)) = self.stream_identity() else {
            return "not in a call";
        };
        let Some(call) = &self.call else {
            return "not in a call";
        };
        let key = if call.guild != 0 {
            StreamKey::Guild {
                guild: call.guild,
                channel: call.channel,
                owner,
            }
        } else {
            StreamKey::Call {
                channel: call.channel,
                owner,
            }
        };
        let role = if watch { Role::Watch } else { Role::Send };
        let generation = STREAM_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
        let tracker = Tracker::new(key, role, me, session, Instant::now());
        let last = tracker.current();
        self.video.streams.insert(
            key,
            Live {
                generation,
                tracker,
                controls: StreamControls::new(),
                source: None,
                connected: false,
                retry: stream_backoff(),
                last,
                started: None,
                remote_quality: watch.then_some((Some(1440), 60)),
                privacy_code: None,
            },
        );
        if watch {
            // A stand-in picture, so the tile has something to draw: 64px squares, a lighter one each third.
            self.video_call_started(cx);
            let (width, height) = (picture_size.0.max(2), picture_size.1.max(2));
            let mut data = Vec::with_capacity((width * height * 4) as usize);
            for y in 0..height {
                for x in 0..width {
                    let cell = (x / 64 + y / 64) % 3;
                    let shade = [40u8, 110, 200][cell as usize];
                    data.extend_from_slice(&[shade, (x / 3) as u8, (y / 2) as u8, 255]);
                }
            }
            self.video.frames.store(dc_voice::RemoteFrame {
                user: owner,
                source: dc_voice::VideoSource::Stream(owner),
                picture: dc_media::Picture {
                    width,
                    height,
                    layout: dc_media::Layout::Rgba,
                    data,
                },
                colour: dc_media::Colour::default(),
            });
        }
        cx.notify();
        "a stream is shown without a connection; nothing was sent"
    }

    #[cfg(feature = "capture")]
    /// The capture-only start of the harness: the synthetic pattern at the lowest settings, ten seconds at most, and
    /// only when nobody else is in the channel. The answer says what happened.
    pub(crate) fn stream_start_synthetic(
        &mut self,
        with_others: bool,
        cx: &mut Context<Self>,
    ) -> &'static str {
        if self.call.as_ref().is_none_or(|call| !call.connected) {
            return "not in a connected call";
        }
        if self.others_present() && !with_others {
            return "refused: someone else is in the channel";
        }
        // `GRAVECORD_SYNTH_STREAM=<width>x<height>@<fps>:<seconds>` (a live measurement in the fixture channel): the same
        // pattern at a real share's size and rate, for that long.
        let asked = std::env::var("GRAVECORD_SYNTH_STREAM")
            .ok()
            .and_then(|text| synthetic_spec(&text));
        let (width, height, fps, bitrate) = match asked {
            Some((width, height, fps, _)) => (width, height, fps, 9_000_000),
            None => HARNESS_SOURCE,
        };
        let seconds = asked.map_or(HARNESS_STREAM_LIMIT, |spec| Duration::from_secs(spec.3));
        self.stream_start(
            StreamSource::Synthetic {
                width,
                height,
                fps,
                bitrate,
            },
            Started {
                name: "Synthetic".to_owned(),
                info: dc_media::screen::Source {
                    id: dc_media::screen::SourceId::Display(1),
                    name: "Synthetic".to_owned(),
                    width,
                    height,
                    refresh_hz: fps,
                    icon: None,
                },
                quality: if asked.is_some() {
                    (dc_media::screen::Resolution::Source, fps)
                } else {
                    (dc_media::screen::Resolution::P480, 5)
                },
                icon: None,
            },
            cx,
        );
        let own = self.video.streams.keys().copied().find(|key| {
            self.stores
                .current_user
                .as_ref()
                .is_some_and(|me| key.owner() == me.id)
        });
        if let Some(key) = own {
            cx.spawn(async move |this, cx| {
                let limit = if with_others {
                    Duration::from_secs(120)
                } else {
                    seconds
                };
                cx.background_executor().timer(limit).await;
                let _ = this.update(cx, |root, cx| root.stream_stop_key(key, cx));
            })
            .detach();
        }
        "started"
    }

    /// The call is left: every stream watched or sent in it ends, and no watch waits for it any more.
    pub(crate) fn streams_stop_all(&mut self, cx: &mut Context<Self>) {
        self.video.pending_watch = None;
        self.video.pending_restart = None;
        self.video.ended_focus = None;
        self.video.ended_failed = false;
        self.video.watched_owners.clear();
        let keys: Vec<StreamKey> = self.video.streams.keys().copied().collect();
        for key in keys {
            self.stream_stop_key(key, cx);
        }
    }

    /// After a voice state: the ended stream is forgotten once its owner streams again or leaves the channel, so a
    /// later end of a stream never watched does not bring its tile back.
    pub(super) fn ended_stream_voice_state(&mut self) {
        let Some(key) = self.video.ended_focus else {
            return;
        };
        let streaming = self
            .stores
            .voice_members(key.guild().unwrap_or(0), key.channel())
            .iter()
            .find(|state| state.user_id == key.owner())
            .map(|state| state.self_stream);
        // A failed stream stays until closed while its owner is in the channel (`FAILED` is not cleared by a voice
        // state); an ended one goes once its owner streams again or leaves.
        let keep = if self.video.ended_failed {
            streaming.is_some()
        } else {
            streaming == Some(false)
        };
        if !keep {
            self.video.ended_focus = None;
            self.video.ended_failed = false;
        }
    }

    /// Close Stream of the ended stream's tile (`Xi` of module 401843, `STREAM_CLOSE`): the tile goes, and the view
    /// with it.
    pub(super) fn close_ended_stream(&mut self, cx: &mut Context<Self>) {
        self.video.ended_failed = false;
        if let Some(key) = self.video.ended_focus.take()
            && self.vv.focus.tile == Some((key.owner(), super::video_tiles::TileKind::Stream))
        {
            self.vv.focus.tile = None;
        }
        cx.notify();
    }

    /// Ends the stream we send, if any (op 19 and the connection).
    pub(crate) fn stream_stop(&mut self, cx: &mut Context<Self>) {
        self.video.pending_restart = None;
        let own: Vec<StreamKey> = self
            .video
            .streams
            .iter()
            .filter(|(_, live)| live.last.role == Role::Send)
            .map(|(key, _)| *key)
            .collect();
        let stopped = !own.is_empty();
        for key in own {
            self.stream_stop_key(key, cx);
        }
        // What the desktop's picker gave ends with the stream, and the desktop stops showing it as shared.
        dc_media::screen::forget_pick();
        // `stopStream` (`D` of module 401843) closes the stream with `canShowFeedback` (module 220162, STREAM_CLOSE).
        if stopped {
            self.possibly_show_feedback(super::feedback::Kind::Stream { streamer: true }, cx);
        }
    }

    pub(super) fn stream_stop_key(&mut self, key: StreamKey, cx: &mut Context<Self>) {
        self.video.watched_owners.remove(&key.owner());
        let Some(mut live) = self.video.streams.remove(&key) else {
            return;
        };
        info!("stream: stop");
        live.controls.stop();
        if live.last.role == Role::Send {
            self.streamer_mode_on_stream(false);
        }
        let _ = live.tracker.stopped();
        let _ = self.requests.send(Request::StreamOp {
            op: Op::StreamDelete,
            data: streams::delete(&key),
        });
        cx.notify();
    }

    /// Watching a stream: op 20; the connection starts when both dispatches arrive.
    pub(super) fn stream_watch(&mut self, key: StreamKey, cx: &mut Context<Self>) {
        let Some((me, session)) = self.stream_identity() else {
            return;
        };
        if self.video.streams.contains_key(&key) {
            return;
        }
        let generation = STREAM_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
        self.video.watched_owners.insert(key.owner());
        let tracker = Tracker::new(key, Role::Watch, me, session, Instant::now());
        let last = tracker.current();
        self.video.streams.insert(
            key,
            Live {
                generation,
                tracker,
                controls: StreamControls::new(),
                source: None,
                connected: false,
                retry: stream_backoff(),
                last,
                started: None,
                remote_quality: None,
                privacy_code: None,
            },
        );
        // The Stream Volume and Mute of this owner, as last chosen.
        self.apply_stream_volume(key.owner());
        let _ = self.requests.send(Request::StreamOp {
            op: Op::StreamWatch,
            data: streams::watch(&key),
        });
        self.stream_watchdog(key, generation, cx);
        cx.notify();
    }

    /// The alert of `handleCameraUnavailable`: Camera Unavailable, the reason, Okay.
    pub(super) fn camera_error_modal(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        use gpui::{IntoElement, div, prelude::*};
        let reason = self.camera_error.clone()?;
        Some(super::modal::render_small(
            super::modal::Spec {
                id: "camera-error-modal",
                title: dc_intl::tr("Camera Unavailable").into(),
                subtitle: Some(div().child(reason).into_any_element()),
                body: None,
                buttons: vec![super::modal::button(
                    "camera-error-okay",
                    dc_intl::tr("Okay"),
                    super::modal::Tone::Primary,
                    |this, _, _| this.camera_error = None,
                )],
                close: Box::new(|this, _, _| this.camera_error = None),
            },
            cx,
        ))
    }

    /// What our own stream was started with.
    pub(super) fn own_started(&self) -> Option<Started> {
        let me = self.stores.current_user.as_ref()?.id;
        self.video
            .streams
            .iter()
            .find(|(key, live)| key.owner() == me && live.last.role == Role::Send)
            .and_then(|(_, live)| live.started.clone())
    }

    /// Picks the camera in Voice & Video or the camera menu: stored in `audio.video_device`, and switched to at once
    /// when our camera is on.
    pub(super) fn choose_camera(&mut self, id: String, cx: &mut Context<Self>) {
        crate::storage::set("audio.video_device", Value::String(id.clone()));
        if let Some(call) = &self.call
            && call.controls.camera_wanted()
        {
            call.controls.set_camera(Some(id));
        }
        cx.notify();
    }

    /// Module 773262 (`getSecureFramesState(streamKey)`): DAVE MLS epoch authenticator of `owner`'s stream.
    pub(super) fn stream_privacy_code_of(&self, owner: u64) -> Option<String> {
        self.video
            .streams
            .iter()
            .find(|(key, _)| key.owner() == owner)
            .and_then(|(_, live)| live.privacy_code.clone())
    }

    /// The stream of `owner` in our call, if we send it, watch it, or the voice state says they go live.
    pub(super) fn video_stream_of(&self, owner: u64) -> Option<StreamInfo> {
        let (_, live) = self
            .video
            .streams
            .iter()
            .find(|(key, _)| key.owner() == owner)?;
        Some(StreamInfo {
            role: live.last.role,
            label: live
                .started
                .as_ref()
                .map(|started| super::go_live::quality_badge(started.quality.0, started.quality.1))
                .or_else(|| {
                    live.remote_quality
                        .map(|(height, fps)| super::go_live::quality_text(height, fps))
                }),
            name: live.started.as_ref().map(|started| started.name.clone()),
            icon: live
                .started
                .as_ref()
                .and_then(|started| started.icon.clone()),
            viewer_ids: live.last.viewer_ids.clone(),
        })
    }

    /// The stream we send, if any.
    /// Whether this client sends a stream or watches one.
    pub(in crate::ui) fn in_a_stream(&self) -> bool {
        !self.video.streams.is_empty()
    }

    pub(super) fn own_stream(&self) -> Option<StreamInfo> {
        let me = self.stores.current_user.as_ref()?.id;
        self.video_stream_of(me)
            .filter(|info| info.role == Role::Send)
    }

    /// Watch Stream on a tile of `owner`'s stream in our call (`watchStream` of module 401843). Several streams
    /// stay watched when that was asked for (`forceMultiple`: the eye button, a shift click) or two of others
    /// already are; else the others stop and the tile is focused.
    pub(super) fn watch_stream_of(&mut self, owner: u64, cx: &mut Context<Self>) {
        self.watch_stream_with(owner, false, cx);
    }

    pub(super) fn watch_stream_with(
        &mut self,
        owner: u64,
        force_multiple: bool,
        cx: &mut Context<Self>,
    ) {
        self.video.unwatched_by_hand.remove(&owner);
        let Some(call) = &self.call else {
            return;
        };
        if !call.connected || self.stream_identity().is_none() {
            // Voice must connect before Go Live streams open (`225123.js` / `505293.js`): queue
            // the watch so `Event::Connected` launches it right after voice is up.
            let others_count = self
                .watched_streams()
                .into_iter()
                .filter(|(other, _)| *other != owner)
                .count();
            if !allows_multiple(force_multiple, others_count) {
                self.vv.focus.tile = Some((owner, super::video_tiles::TileKind::Stream));
                cx.notify();
            }
            self.video.pending_watch = Some((owner, force_multiple));
            return;
        }
        let (guild, channel) = (call.guild, call.channel);
        let others: Vec<u64> = self
            .watched_streams()
            .into_iter()
            .map(|(other, _)| other)
            .filter(|other| *other != owner)
            .collect();
        let multiple = allows_multiple(force_multiple, others.len());
        if !multiple {
            for other in others {
                self.unwatch_stream_of(other, cx);
            }
            self.vv.focus.tile = Some((owner, super::video_tiles::TileKind::Stream));
            cx.notify();
        }
        let key = if guild != 0 {
            StreamKey::Guild {
                guild,
                channel,
                owner,
            }
        } else {
            StreamKey::Call { channel, owner }
        };
        self.stream_watch(key, cx);
    }

    /// Module 505293 `x`: in a DM call every stream is watched without asking, and a watched stream that ended while
    /// its owner is still live is watched again, without moving the focus (`watchStream(..., {noFocus: true})`).
    /// Without it a stream the server ended (or a call that started over) left the Watch Stream card, and pressing it
    /// went through joining the call. Not for owners this account stopped watching by hand, until they stop streaming.
    pub(super) fn dm_auto_watch(&mut self, cx: &mut Context<Self>) {
        let Some(call) = self
            .call
            .as_ref()
            .filter(|call| call.guild == 0 && call.connected)
        else {
            return;
        };
        let channel = call.channel;
        if self.stream_identity().is_none() {
            return;
        }
        let me = self.stores.current_user.as_ref().map(|user| user.id);
        let streamers = self.streamers_in_call().unwrap_or_default();
        self.video
            .unwatched_by_hand
            .retain(|owner| streamers.contains(owner));
        for owner in streamers {
            if Some(owner) == me || self.video.unwatched_by_hand.contains(&owner) {
                continue;
            }
            let watching = self.video.streams.iter().any(|(key, live)| {
                key.owner() == owner
                    && live.last.role == Role::Watch
                    && !matches!(live.last.status, streams::StreamStatus::Ended(_))
            });
            if !watching {
                info!("stream: watching a DM call stream on its own");
                self.stream_watch(StreamKey::Call { channel, owner }, cx);
            }
        }
    }

    /// Watch Stream on a tile of the call `(guild, channel)` (`handleSelectParticipant` of module 540462:
    /// `selectVoiceChannel` of the tile's own call when this account is not in it, then `watchStream`). The call is
    /// the one the tile belongs to, not the channel open in the main window: the popped-out or full-screen call shows
    /// tiles while the main window may show another conversation.
    pub(super) fn watch_stream_joining(
        &mut self,
        guild: u64,
        channel: u64,
        owner: u64,
        cx: &mut Context<Self>,
    ) {
        if self.call.as_ref().map(|c| (c.guild, c.channel)) != Some((guild, channel)) {
            if guild == 0 {
                self.join_dm_call(channel, false, cx);
            } else {
                self.join_voice(guild, channel, cx);
            }
        }
        self.watch_stream_of(owner, cx);
    }

    /// Whether `owner` is live in the call here.
    fn streams_in_call(&self, owner: u64) -> bool {
        self.call.as_ref().is_some_and(|call| {
            self.stores
                .voice_members(call.guild, call.channel)
                .into_iter()
                .any(|state| state.user_id == owner && state.self_stream)
        })
    }

    /// Voice connected (and our voice state is present), or the call is gone: launch or drop the pending watch.
    pub(super) fn stream_pending_watch(&mut self, cx: &mut Context<Self>) {
        let Some(call) = &self.call else {
            self.video.pending_watch = None;
            return;
        };
        if call.connected
            && self.stream_identity().is_some()
            && let Some((owner, multiple)) = self.video.pending_watch.take()
            && self.streams_in_call(owner)
        {
            self.watch_stream_with(owner, multiple, cx);
        }
    }

    /// Gives the call's stream audio mix the level stored for `owner`'s stream.
    pub(super) fn apply_stream_volume(&self, owner: u64) {
        if let Some(call) = &self.call {
            call.controls
                .hub()
                .set_stream_volume(owner, super::stream_volume::gain(owner));
        }
    }

    /// Stops watching `owner`'s stream (the tile menu).
    pub(super) fn unwatch_stream_of(&mut self, owner: u64, cx: &mut Context<Self>) {
        self.video.unwatched_by_hand.insert(owner);
        let key = self
            .video
            .streams
            .iter()
            .find(|(key, live)| key.owner() == owner && live.last.role == Role::Watch)
            .map(|(key, _)| *key);
        if let Some(key) = key {
            self.stream_stop_key(key, cx);
            self.possibly_show_feedback(super::feedback::Kind::Stream { streamer: false }, cx);
        }
    }

    /// The 30 second rendezvous bound: fails the stream when the gateway never names its server.
    fn stream_watchdog(&mut self, key: StreamKey, generation: u64, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(streams::RENDEZVOUS_TIMEOUT + Duration::from_secs(1))
                .await;
            let _ = this.update(cx, |root, cx| {
                let update = root
                    .video
                    .streams
                    .get_mut(&key)
                    .filter(|live| live.generation == generation)
                    .and_then(|live| live.tracker.tick(Instant::now()));
                if let Some(update) = update {
                    root.stream_changed(update, true, cx);
                }
            });
        })
        .detach();
    }

    /// The `STREAM_*` dispatches of the main gateway.
    pub(super) fn stream_dispatch(&mut self, name: &str, data: &Value, cx: &mut Context<Self>) {
        if !name.starts_with("STREAM_") {
            return;
        }
        let Some(dispatch) = streams::parse_dispatch(name, data) else {
            return;
        };
        let key = dispatch.key();
        let ended_by_server = matches!(dispatch, Dispatch::Delete { .. });
        let stage = self
            .call
            .as_ref()
            .is_some_and(|call| self.is_stage_voice_channel(call.guild, call.channel));
        if let Some(live) = self.video.streams.get_mut(&key) {
            let step = live.tracker.dispatch(&dispatch, Instant::now());
            if let Some(mut join) = step.join {
                join.stage = stage;
                let hub = match &self.call {
                    Some(call) => call.controls.hub(),
                    None => return,
                };
                if live.connected {
                    // `STREAM_SERVER_UPDATE` of a stream already connected (module 753181 `t.connect(endpoint,
                    // token)`): the old connection ends and its late events are dropped by generation.
                    live.controls = live.controls.renew();
                    live.generation = STREAM_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
                    live.remote_quality = None;
                    info!("stream: server named again, reconnecting");
                } else {
                    info!("stream: both dispatches in, connecting");
                }
                live.connected = true;
                let source = live.source;
                let controls = live.controls.clone();
                let generation = live.generation;
                let _ = self.requests.send(Request::StreamConnect {
                    join,
                    source,
                    hub,
                    controls,
                    generation,
                });
            }
            if let Some(update) = step.update {
                self.stream_changed(update, !ended_by_server, cx);
            }
        }
        if ended_by_server
            && self
                .video
                .pending_restart
                .as_ref()
                .is_some_and(|pending| pending.key == key)
            && let Some(PendingRestart {
                source,
                started,
                focus,
                ..
            }) = self.video.pending_restart.take()
        {
            self.stream_start(source, started, cx);
            self.vv.focus.tile = focus;
        }
    }

    /// An event of a stream's own voice connection.
    pub(super) fn on_stream_event(
        &mut self,
        generation: u64,
        key: StreamKey,
        event: StreamEvent,
        cx: &mut Context<Self>,
    ) {
        info!(?event, "stream connection event");
        let Some(live) = self
            .video
            .streams
            .get_mut(&key)
            .filter(|live| live.generation == generation)
        else {
            return;
        };
        if let StreamEvent::Quality { height, fps } = event {
            live.remote_quality = Some((height, fps));
            cx.notify();
            return;
        }
        if let StreamEvent::Live { privacy_code } = &event {
            live.privacy_code = privacy_code.clone();
            live.retry.succeed();
        } else if matches!(event, StreamEvent::Connected) {
            live.retry.succeed();
        }
        if let StreamEvent::Ended { reason } = &event
            && !dc_voice::ended_locally(reason)
            && let Some((join, update)) = live.tracker.lost()
        {
            // Module 921747 `_handleDisconnect` + 225123 `StreamRTCConnectionStore`: ping the
            // stream server (`OP 21 STREAM_PING`) and reconnect after backoff once voice is up.
            let delay = live.retry.fail(&mut rand::rng());
            live.controls = live.controls.renew();
            live.generation = STREAM_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
            live.remote_quality = None;
            let generation = live.generation;
            info!(
                ?reason,
                delay_ms = delay.as_millis() as u64,
                "stream connection lost; reconnecting"
            );
            let _ = self.requests.send(Request::StreamOp {
                op: Op::StreamPing,
                data: streams::ping(&key),
            });
            if let Some(update) = update {
                self.stream_changed(update, true, cx);
            }
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(delay).await;
                let _ = this.update(cx, |root, cx| {
                    root.stream_reconnect(key, generation, join, cx)
                });
            })
            .detach();
            return;
        }
        if let Some(update) = live.tracker.connection(&event) {
            self.stream_changed(update, true, cx);
        }
    }

    /// Capture only: the watched stream of `owner` fails as a connection that ended for good would make it.
    #[cfg(feature = "capture")]
    pub(crate) fn script_stream_fail(&mut self, owner: u64, cx: &mut Context<Self>) -> String {
        let key = self
            .video
            .streams
            .iter()
            .find(|(key, live)| key.owner() == owner && live.last.role == Role::Watch)
            .map(|(key, _)| *key);
        let Some(key) = key else {
            return "no watched stream of that owner".to_owned();
        };
        let update = self.video.streams.get_mut(&key).and_then(|live| {
            live.tracker.connection(&StreamEvent::Ended {
                reason: dc_voice::DisconnectReason::Failed("harness"),
            })
        });
        match update {
            Some(update) => {
                self.stream_changed(update, true, cx);
                "stream failed".to_owned()
            }
            None => "no status change".to_owned(),
        }
    }

    /// The backoff of a lost stream connection ran out: connect again, unless the stream ended or another connection
    /// took its place meanwhile. If voice itself is still reconnecting, defer until voice connects first so the
    /// stream never races ahead of voice on a degraded link.
    fn stream_reconnect(
        &mut self,
        key: StreamKey,
        generation: u64,
        mut join: streams::StreamJoin,
        cx: &mut Context<Self>,
    ) {
        let Some(call) = self.call.as_ref() else {
            return;
        };
        join.stage = self.is_stage_voice_channel(call.guild, call.channel);
        let Some(live) = self
            .video
            .streams
            .get(&key)
            .filter(|live| live.generation == generation)
        else {
            return;
        };
        if !call.connected {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let _ = this.update(cx, |root, cx| {
                    root.stream_reconnect(key, generation, join, cx)
                });
            })
            .detach();
            return;
        }
        let hub = call.controls.hub();
        let _ = self.requests.send(Request::StreamConnect {
            join,
            source: live.source,
            hub,
            controls: live.controls.clone(),
            generation,
        });
    }

    /// Records a status change; an ended stream is dropped, and the gateway told when it does not know yet.
    fn stream_changed(&mut self, update: StreamUpdate, tell_gateway: bool, cx: &mut Context<Self>) {
        info!(status = ?update.status, viewers = update.viewers, "stream status");
        let key = update.key;
        if let StreamStatus::Ended(reason) = update.status {
            if reason == EndReason::StreamFull {
                self.stream_was_full(key.to_string(), cx);
            }
            if let Some(live) = self.video.streams.remove(&key) {
                let focused =
                    self.vv.focus.tile == Some((key.owner(), super::video_tiles::TileKind::Stream));
                if live.last.role == Role::Send {
                    self.streamer_mode_on_stream(false);
                    self.video.pending_restart = None;
                    if focused {
                        self.vv.focus.tile = None;
                    }
                    self.video.frames.retain(|&(user, source)| {
                        !(user == key.owner() && source == VideoSource::Stream(key.owner()))
                    });
                }
                // `STREAM_DELETE` (module 616356): ENDED unless unavailable or unauthorized; kept only for the
                // stream on screen (`b !== r && w(r)`), and never in a Stage (module 566331 closes it there).
                if !tell_gateway
                    && live.last.role == Role::Watch
                    && focused
                    && matches!(
                        reason,
                        EndReason::UserRequested | EndReason::Other | EndReason::RateLimited
                    )
                    && !self.is_stage_voice_channel(key.guild().unwrap_or(0), key.channel())
                {
                    self.video.ended_focus = Some(key);
                    self.video.ended_failed = false;
                }
                // Module 768088: a watched stream on screen that failed stays as "Stream failed to start :(".
                if reason == EndReason::Failed
                    && live.last.role == Role::Watch
                    && focused
                    && !self.is_stage_voice_channel(key.guild().unwrap_or(0), key.channel())
                {
                    self.video.ended_focus = Some(key);
                    self.video.ended_failed = true;
                }
                live.controls.stop();
                if tell_gateway && reason != EndReason::StreamFull {
                    let _ = self.requests.send(Request::StreamOp {
                        op: Op::StreamDelete,
                        data: streams::delete(&key),
                    });
                }
            }
            if !self.streams_in_call(key.owner()) {
                self.video.watched_owners.remove(&key.owner());
            }
        } else if let Some(live) = self.video.streams.get_mut(&key) {
            // `SE`: a viewer came or went while the stream stayed live; we are not counted among a stream's viewers.
            let was = live.last.clone();
            if was.status == StreamStatus::Live && update.status == StreamStatus::Live {
                let own = |role: Role, viewers: usize| match role {
                    Role::Watch => viewers.saturating_sub(1),
                    Role::Send => viewers,
                };
                if let Some(sound) = super::voice_sounds::viewer_sound(
                    own(was.role, was.viewers),
                    own(update.role, update.viewers),
                ) {
                    crate::sounds::play_event(sound);
                }
            }
            live.last = update;
        }
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_third_stream_joins_the_two_already_watched() {
        assert!(!super::allows_multiple(false, 0));
        assert!(!super::allows_multiple(false, 1));
        assert!(super::allows_multiple(false, 2));
        assert!(super::allows_multiple(true, 0));
    }

    use super::*;

    fn frame(user: u64, source: VideoSource) -> RemoteFrame {
        RemoteFrame {
            user,
            source,
            picture: dc_media::Picture {
                width: 2,
                height: 2,
                layout: dc_media::Layout::Rgba,
                data: vec![0; 16],
            },
            colour: dc_media::Colour::default(),
        }
    }

    #[test]
    fn the_latest_picture_per_source_is_kept_and_repaints_coalesce() {
        let frames = Frames::default();
        assert!(!frames.take_dirty());
        frames.store(frame(1, VideoSource::Camera));
        frames.store(frame(1, VideoSource::Camera));
        frames.store(frame(1, VideoSource::Stream(1)));
        assert!(frames.take_dirty(), "one repaint for three pictures");
        assert!(!frames.take_dirty());
        assert!(frames.latest(1, VideoSource::Camera).is_some());
        assert!(frames.latest(2, VideoSource::Camera).is_none());
        assert_eq!(frames.seen.load(Ordering::Relaxed), 3);
        frames.clear();
        assert!(frames.latest(1, VideoSource::Stream(1)).is_none());
    }

    #[test]
    fn a_picture_wakes_the_task_at_once_and_none_is_lost() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        let frames = Frames::default();
        // Nothing arrived: the idle check ends the wait.
        let started = std::time::Instant::now();
        // The timer is made inside the runtime.
        runtime.block_on(async {
            frames
                .arrival(tokio::time::sleep(Duration::from_millis(30)))
                .await
        });
        assert!(started.elapsed() >= Duration::from_millis(25));
        // A picture stored before the task waits is not lost, and the wait ends without the idle check.
        frames.store(frame(1, VideoSource::Stream(1)));
        let started = std::time::Instant::now();
        runtime.block_on(frames.arrival(std::future::pending()));
        assert!(started.elapsed() < Duration::from_millis(25));
        assert!(frames.take_dirty());
        // Pictures until the task took the last one wake it once.
        frames.store(frame(1, VideoSource::Stream(1)));
        frames.store(frame(1, VideoSource::Stream(1)));
        runtime.block_on(frames.arrival(std::future::pending()));
        assert!(frames.take_dirty());
        // The timer is made inside the runtime.
        runtime.block_on(async {
            frames
                .arrival(tokio::time::sleep(Duration::from_millis(5)))
                .await
        });
        assert!(!frames.take_dirty());
    }
}

#[cfg(test)]
mod camera_text_tests {
    use super::camera_failure_text;

    #[test]
    fn only_a_missing_camera_reads_as_undetected() {
        assert_eq!(
            camera_failure_text(dc_media::camera::NOT_FOUND),
            "Uh oh, we can't detect any camera."
        );
        let busy = "Camera is busy or unavailable.";
        assert_eq!(camera_failure_text(busy), busy);
        assert_eq!(
            camera_failure_text("Camera RGB frame is not 24-bit uncompressed"),
            "Camera RGB frame is not 24-bit uncompressed"
        );
    }

    #[test]
    fn occlusion_rect_check_distinguishes_covered_from_side_by_side() {
        use super::rect_substantially_covers;
        // Fullscreen window completely covered by another app on the same monitor.
        assert!(rect_substantially_covers(
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1080)
        ));
        // Maximized app covering 95% (leaving only taskbar strip).
        assert!(rect_substantially_covers(
            (0, 0, 1920, 1080),
            (0, 0, 1920, 1040)
        ));
        // Side-by-side half-screen window does NOT substantially cover it.
        assert!(!rect_substantially_covers(
            (0, 0, 1920, 1080),
            (0, 0, 960, 1080)
        ));
        // Window on a second monitor does not overlap at all.
        assert!(!rect_substantially_covers(
            (0, 0, 1920, 1080),
            (1920, 0, 3840, 1080)
        ));
    }
}
