//! Plays YouTube videos underneath the Slint scene, using libmpv.
//!
//! Everything here runs on the main thread, except `yt-dlp`, which runs on a
//! background thread because it takes several seconds.

use std::cell::{Cell, RefCell};
use std::ffi::{CStr, CString, c_void};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use libmpv2::events::Event;
use libmpv2::mpv_end_file_reason;
use libmpv2::render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};
use libmpv2::{Mpv, MpvStr};
use slint::{ComponentHandle, GraphicsAPI, RenderingState};

use crate::Dashboard;
use crate::config::YoutubeConfig;
use crate::widget::Widget;

const WIDGET_ID: i32 = 6;
const POLL_INTERVAL: Duration = Duration::from_millis(100);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(90);
const ERROR_DISPLAY: Duration = Duration::from_secs(10);
const IDLE_STATUS: &str = "No video playing";

pub struct YoutubeWidget {
    config: YoutubeConfig,
    player: Option<Rc<Player>>,
}

impl YoutubeWidget {
    pub fn new(config: YoutubeConfig) -> Self {
        Self {
            config,
            player: None,
        }
    }

    fn is_busy(&self) -> bool {
        self.player.as_ref().is_some_and(|p| p.is_busy())
    }
}

impl Widget for YoutubeWidget {
    fn id(&self) -> i32 {
        WIDGET_ID
    }

    fn name(&self) -> &'static str {
        "youtube"
    }

    fn init(&mut self, dashboard: &Dashboard) {
        dashboard.set_video_status(IDLE_STATUS.into());
        let mpv = match create_mpv(&self.config) {
            Ok(mpv) => mpv,
            Err(e) => {
                log::error!("YouTube: could not start mpv: {e}");
                return;
            }
        };
        let player = Rc::new(Player {
            mpv,
            format: format_selector(self.config.max_height),
            dashboard: dashboard.as_weak(),
            phase: RefCell::new(Phase::Idle),
            can_render: Cell::new(false),
            timer: slint::Timer::default(),
        });
        install_renderer(&player, dashboard);

        let p = Rc::clone(&player);
        dashboard.on_play_video(move |id| p.play(&id));
        let p = Rc::clone(&player);
        dashboard.on_toggle_video_pause(move || p.toggle_pause());
        let p = Rc::clone(&player);
        dashboard.on_stop_video(move || p.stop_and_leave());
        self.player = Some(player);
    }

    fn on_deactivate(&self) {
        if let Some(player) = &self.player {
            player.stop();
        }
    }

    fn is_active(&self) -> bool {
        self.is_busy()
    }

    fn holds_screen(&self) -> bool {
        self.is_busy()
    }
}

/// Stream addresses returned by yt-dlp.
struct Streams {
    video: String,
    /// Set when YouTube delivers the sound separately.
    audio: Option<String>,
}

enum Phase {
    Idle,
    /// Waiting for yt-dlp.
    Resolving {
        result: Receiver<Result<Streams, String>>,
        cancelled: Arc<AtomicBool>,
    },
    /// Handed to mpv: buffering or playing.
    Playing,
    /// Showing an error message until the given time.
    Error(Instant),
}

struct Player {
    /// Lives until the process exits, so the render context can borrow it.
    mpv: &'static Mpv,
    format: String,
    dashboard: slint::Weak<Dashboard>,
    phase: RefCell<Phase>,
    can_render: Cell<bool>,
    timer: slint::Timer,
}

// Never hold a borrow of `phase` while invoking a dashboard callback: those
// can call back into the player through `Widget::on_deactivate`.
impl Player {
    fn is_busy(&self) -> bool {
        !matches!(*self.phase.borrow(), Phase::Idle)
    }

    fn set_status(&self, status: &str) {
        if let Some(dashboard) = self.dashboard.upgrade() {
            dashboard.set_video_status(status.into());
        }
    }

    fn play(self: &Rc<Self>, video_id: &str) {
        self.stop();
        let Some(dashboard) = self.dashboard.upgrade() else {
            return;
        };
        log::info!("YouTube: playing {video_id}");
        if self.can_render.get() {
            let (tx, result) = mpsc::channel();
            let cancelled = Arc::new(AtomicBool::new(false));
            let thread_cancelled = Arc::clone(&cancelled);
            let format = self.format.clone();
            let url = format!("https://www.youtube.com/watch?v={video_id}");
            std::thread::spawn(move || {
                let _ = tx.send(resolve(&format, &url, &thread_cancelled));
            });
            *self.phase.borrow_mut() = Phase::Resolving { result, cancelled };
            self.set_status("Loading video…");
        } else {
            self.fail("This display cannot show video");
        }

        let player = Rc::downgrade(self);
        self.timer
            .start(slint::TimerMode::Repeated, POLL_INTERVAL, move || {
                if let Some(player) = player.upgrade() {
                    player.poll();
                }
            });
        dashboard.set_blanked(false);
        dashboard.invoke_activate_widget(WIDGET_ID);
    }

    fn toggle_pause(&self) {
        if matches!(*self.phase.borrow(), Phase::Playing)
            && let Err(e) = self.mpv.command("cycle", &["pause"])
        {
            log::error!("YouTube: pause failed: {e}");
        }
    }

    /// Stop playback without switching widgets.
    fn stop(&self) {
        let previous = self.phase.replace(Phase::Idle);
        self.timer.stop();
        match previous {
            Phase::Idle => return,
            Phase::Resolving { cancelled, .. } => cancelled.store(true, Ordering::Relaxed),
            Phase::Playing | Phase::Error(_) => {
                if matches!(previous, Phase::Playing) {
                    log::info!("YouTube: stopped");
                }
                if let Err(e) = self.mpv.command("stop", &[]) {
                    log::error!("YouTube: stop failed: {e}");
                }
            }
        }
        self.set_status(IDLE_STATUS);
    }

    /// Stop playback and let the dashboard show the next active widget.
    fn stop_and_leave(&self) {
        if !self.is_busy() {
            return;
        }
        self.stop();
        if let Some(dashboard) = self.dashboard.upgrade() {
            dashboard.invoke_deactivate_widget();
        }
    }

    fn fail(&self, message: &str) {
        log::error!("YouTube: {message}");
        *self.phase.borrow_mut() = Phase::Error(Instant::now() + ERROR_DISPLAY);
        self.set_status(message);
    }

    fn poll(&self) {
        self.poll_mpv();

        let mut resolved = None;
        let mut expired = false;
        match &*self.phase.borrow() {
            Phase::Resolving { result, .. } => match result.try_recv() {
                Ok(result) => resolved = Some(result),
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    resolved = Some(Err("Could not run yt-dlp".into()));
                }
            },
            Phase::Error(until) => expired = Instant::now() >= *until,
            Phase::Idle | Phase::Playing => {}
        }
        match resolved {
            Some(Ok(streams)) => match self.load(&streams) {
                Ok(()) => *self.phase.borrow_mut() = Phase::Playing,
                Err(e) => self.fail(&format!("Could not start video: {}", describe(&e))),
            },
            Some(Err(message)) => self.fail(&message),
            None => {}
        }
        if expired {
            self.stop_and_leave();
        }
    }

    fn load(&self, streams: &Streams) -> libmpv2::Result<()> {
        self.mpv
            .command("change-list", &["audio-files", "clr", ""])?;
        if let Some(audio) = &streams.audio {
            self.mpv
                .command("change-list", &["audio-files", "append", audio])?;
        }
        self.mpv.set_property("pause", "no")?;
        self.mpv.command("loadfile", &[&streams.video, "replace"])
    }

    /// Events of an earlier video can still be queued, so they only count
    /// while a video is playing.  (`stop` reports `Stop`, which is ignored.)
    fn poll_mpv(&self) {
        let playing = matches!(*self.phase.borrow(), Phase::Playing);
        while let Some(event) = self.mpv.wait_event(0.0) {
            if !playing {
                continue;
            }
            match event {
                Ok(Event::PlaybackRestart) => self.set_status(""),
                Ok(Event::EndFile(mpv_end_file_reason::Eof)) => {
                    log::info!("YouTube: video ended");
                    self.stop_and_leave();
                    return;
                }
                Ok(_) => {}
                Err(e) => {
                    self.fail(&format!("Could not play video: {}", describe(&e)));
                    return;
                }
            }
        }
    }
}

/// libmpv's errors only print as numbers, so name the ones a viewer may see.
fn describe(error: &libmpv2::Error) -> &'static str {
    use libmpv2::mpv_error;
    match error {
        libmpv2::Error::Raw(mpv_error::LoadingFailed) => "the stream could not be loaded",
        libmpv2::Error::Raw(mpv_error::UnknownFormat) => "unsupported video format",
        libmpv2::Error::Raw(mpv_error::AoInitFailed) => "no sound output",
        libmpv2::Error::Raw(mpv_error::VoInitFailed) => "no video output",
        libmpv2::Error::Raw(mpv_error::NothingToPlay) => "nothing to play",
        _ => "mpv error",
    }
}
fn format_selector(max_height: u32) -> String {
    let video = format!("[vcodec^=avc1][height<={max_height}][fps<=30]");
    format!("bv*{video}+ba[acodec^=mp4a]/b{video}[acodec^=mp4a]")
}

fn create_mpv(config: &YoutubeConfig) -> libmpv2::Result<&'static Mpv> {
    let mpv = Mpv::with_initializer(|init| {
        init.set_option("vo", "libmpv")?;
        init.set_option("hwdec", config.hwdec.as_str())?;
        init.set_option("audio-device", config.audio_device.as_str())?;
        // Never block the UI thread waiting for a frame's display time.
        init.set_option("video-timing-offset", "0")?;
        // mpv's Lua scripts crash in LuaJIT on the Pi, so load none of them.
        // Options unknown to the installed mpv version are ignored.
        for option in [
            "ytdl",
            "load-scripts",
            "osc",
            "load-stats-overlay",
            "load-console",
            "load-auto-profiles",
            "load-select",
            "load-positioning",
            "load-commands",
            "load-context-menu",
        ] {
            if let Err(e) = init.set_option(option, "no") {
                log::debug!("YouTube: could not disable {option}: {e}");
            }
        }
        Ok(())
    })?;
    if let Ok(version) = mpv.get_property::<MpvStr>("mpv-version") {
        log::info!("YouTube: using {}", &*version);
    }
    Ok(Box::leak(Box::new(mpv)))
}

/// Ask yt-dlp for the stream addresses.  Blocks; run on a background thread.
fn resolve(format: &str, url: &str, cancelled: &AtomicBool) -> Result<Streams, String> {
    let mut child = Command::new("yt-dlp")
        .args(["--no-playlist", "-f", format, "-g", "--", url])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not run yt-dlp: {e}"))?;

    // The output is far smaller than a pipe buffer, so yt-dlp cannot block.
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(e) => return Err(format!("Could not run yt-dlp: {e}")),
        }
        let timed_out = started.elapsed() > RESOLVE_TIMEOUT;
        if timed_out || cancelled.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Finding the video took too long".into());
        }
        std::thread::sleep(POLL_INTERVAL);
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("Could not run yt-dlp: {e}"))?;
    if !output.status.success() {
        return Err("This video is not available".into());
    }
    parse_streams(&String::from_utf8_lossy(&output.stdout))
        .ok_or_else(|| "This video is not available".into())
}

fn parse_streams(output: &str) -> Option<Streams> {
    let mut lines = output.lines().map(str::trim).filter(|l| !l.is_empty());
    Some(Streams {
        video: lines.next()?.to_string(),
        audio: lines.next().map(str::to_string),
    })
}

type ProcLoader<'a> = &'a dyn Fn(&CStr) -> *const c_void;

/// Address of a [`ProcLoader`] on the stack of [`create_render_context`].
/// mpv only resolves OpenGL functions while the context is being created.
struct LoaderPtr(*const c_void);

fn get_proc_address(ctx: &LoaderPtr, name: &str) -> *mut c_void {
    let Ok(name) = CString::new(name) else {
        return std::ptr::null_mut();
    };
    // SAFETY: see `LoaderPtr`.
    let loader = unsafe { *(ctx.0 as *const ProcLoader<'_>) };
    loader(&name) as *mut c_void
}

fn create_render_context(
    mpv: &'static Mpv,
    loader: ProcLoader<'_>,
) -> libmpv2::Result<RenderContext<'static>> {
    mpv.create_render_context(vec![
        RenderParam::ApiType(RenderParamApiType::OpenGl),
        RenderParam::InitParams(OpenGLInitParams {
            get_proc_address,
            ctx: LoaderPtr(&raw const loader as *const c_void),
        }),
    ])
}

/// Draw the video just before Slint draws its scene on top.
fn install_renderer(player: &Rc<Player>, dashboard: &Dashboard) {
    let player = Rc::clone(player);
    let mut context: Option<RenderContext<'static>> = None;
    let result = dashboard
        .window()
        .set_rendering_notifier(move |state, api| match state {
            RenderingState::RenderingSetup => {
                let GraphicsAPI::NativeOpenGL {
                    get_proc_address: loader,
                } = api
                else {
                    log::error!("YouTube: video needs an OpenGL renderer");
                    return;
                };
                match create_render_context(player.mpv, *loader) {
                    Ok(mut ctx) => {
                        let weak = player.dashboard.clone();
                        // Runs on an mpv thread and must not call mpv.
                        ctx.set_update_callback(move || {
                            let _ = weak.upgrade_in_event_loop(|d| d.window().request_redraw());
                        });
                        context = Some(ctx);
                        player.can_render.set(true);
                    }
                    Err(e) => log::error!("YouTube: could not set up drawing: {e}"),
                }
            }
            RenderingState::BeforeRendering => {
                let (Some(ctx), Some(dashboard)) = (&context, player.dashboard.upgrade()) else {
                    return;
                };
                let playing = matches!(*player.phase.borrow(), Phase::Playing);
                if !playing || dashboard.get_current_widget() != WIDGET_ID {
                    return;
                }
                let size = dashboard.window().size();
                if let Err(e) =
                    ctx.render::<LoaderPtr>(0, size.width as i32, size.height as i32, true)
                {
                    log::error!("YouTube: drawing failed: {e}");
                }
            }
            RenderingState::RenderingTeardown => {
                player.can_render.set(false);
                if let Some(mut ctx) = context.take() {
                    // Dropping frees the callback before mpv stops using it,
                    // so replace it with one that owns no data.
                    ctx.set_update_callback(|| {});
                }
            }
            _ => {}
        });
    if let Err(e) = result {
        log::error!("YouTube: this renderer cannot show video: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_one_or_two_streams() {
        let streams = parse_streams("https://v\nhttps://a\n").unwrap();
        assert_eq!(streams.video, "https://v");
        assert_eq!(streams.audio.as_deref(), Some("https://a"));
        assert!(parse_streams("https://v\n").unwrap().audio.is_none());
        assert!(parse_streams("\n").is_none());
    }

    #[test]
    fn format_respects_max_height() {
        assert_eq!(
            format_selector(480),
            "bv*[vcodec^=avc1][height<=480][fps<=30]+ba[acodec^=mp4a]\
             /b[vcodec^=avc1][height<=480][fps<=30][acodec^=mp4a]"
        );
    }
}
