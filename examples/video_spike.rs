//! Throwaway test: can libmpv draw video underneath a Slint UI?
//!
//! Usage: video_spike <file-or-url> [hwdec] [audio-device] [seconds]
//! `hwdec` is e.g. `no`, `v4l2m2m-copy` or `drm`. Prints statistics every 5s.

use std::cell::Cell;
use std::ffi::{CString, c_void};
use std::rc::Rc;
use std::time::{Duration, Instant};

use libmpv2::Mpv;
use libmpv2::events::Event;
use libmpv2::render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};
use slint::{ComponentHandle, GraphicsAPI, RenderingState};

slint::slint! {
    export component Spike inherits Window {
        in property <string> status: "Loading";
        background: black;
        preferred-width: 1280px;
        preferred-height: 720px;
        Text {
            x: 20px;
            y: 20px;
            text: root.status;
            color: yellow;
            font-size: 24px;
        }
    }
}

type ProcLoader<'a> = &'a dyn Fn(&std::ffi::CStr) -> *const c_void;

/// Holds the address of a [`ProcLoader`] on the caller's stack. mpv only
/// resolves GL functions inside `create_render_context`, so it never outlives
/// the loader.
struct LoaderPtr(*const c_void);

fn get_proc_address(ctx: &LoaderPtr, name: &str) -> *mut c_void {
    let Ok(name) = CString::new(name) else {
        return std::ptr::null_mut();
    };
    // SAFETY: see `LoaderPtr`.
    let loader = unsafe { *(ctx.0 as *const ProcLoader<'_>) };
    loader(&name) as *mut c_void
}

const FORMAT: &str = "bv*[vcodec^=avc1][height<=720][fps<=30]+ba[acodec^=mp4a]/b[vcodec^=avc1][height<=720][fps<=30]";

/// Returns the video URL and, if it is separate, the audio URL.
fn resolve(source: &str) -> (String, Option<String>) {
    if !source.starts_with("https://") {
        return (source.to_string(), None);
    }
    let output = std::process::Command::new("yt-dlp")
        .args(["--no-playlist", "-f", FORMAT, "-g", "--", source])
        .stderr(std::process::Stdio::inherit())
        .output()
        .expect("run yt-dlp");
    assert!(output.status.success(), "yt-dlp failed");
    let urls = String::from_utf8(output.stdout).expect("yt-dlp output is UTF-8");
    let mut urls = urls.lines().map(str::to_string);
    (urls.next().expect("yt-dlp returned no URL"), urls.next())
}

fn stats(mpv: &Mpv, rendered: u64, started: Instant) -> String {
    let int = |name| mpv.get_property::<i64>(name).unwrap_or(-1);
    let num = |name| mpv.get_property::<f64>(name).unwrap_or(f64::NAN);
    let text = |name| {
        mpv.get_property::<String>(name)
            .unwrap_or_else(|_| "?".into())
    };
    format!(
        "t={:.0}s {}x{} {} hwdec={} source_fps={:.1} drawn={} late_drops={} decoder_drops={} avsync={:.3}s",
        started.elapsed().as_secs_f32(),
        int("width"),
        int("height"),
        text("video-format"),
        text("hwdec-current"),
        num("container-fps"),
        rendered,
        int("frame-drop-count"),
        int("decoder-frame-drop-count"),
        num("avsync"),
    )
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(source) = args.first().cloned() else {
        eprintln!("usage: video_spike <file-or-url> [hwdec] [audio-device] [seconds]");
        std::process::exit(2);
    };
    let hwdec = args.get(1).map_or("no", String::as_str);
    let audio = args.get(2).map_or("auto", String::as_str);
    let limit = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(600);

    let (video, separate_audio) = resolve(&source);
    println!("separate audio stream: {}", separate_audio.is_some());

    // Leaked on purpose: the render context borrows it until process exit.
    let mpv: &'static Mpv = Box::leak(Box::new(
        Mpv::with_initializer(|init| {
            init.set_option("vo", "libmpv")?;
            init.set_option("hwdec", hwdec)?;
            init.set_option("audio-device", audio)?;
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
                    println!("could not disable {option}: {e}");
                }
            }
            // Never block the UI thread waiting for a frame's display time.
            init.set_option("video-timing-offset", "0")?;
            Ok(())
        })
        .expect("create mpv"),
    ));

    let ui = Spike::new().expect("create window");
    let rendered = Rc::new(Cell::new(0u64));
    let mut context: Option<RenderContext<'static>> = None;

    let weak = ui.as_weak();
    let draw_count = Rc::clone(&rendered);
    ui.window()
        .set_rendering_notifier(move |state, api| match state {
            RenderingState::RenderingSetup => {
                let GraphicsAPI::NativeOpenGL {
                    get_proc_address: loader,
                } = api
                else {
                    panic!("OpenGL renderer required (try SLINT_BACKEND=winit-femtovg)");
                };
                let loader: ProcLoader<'_> = *loader;
                let mut ctx = mpv
                    .create_render_context(vec![
                        RenderParam::ApiType(RenderParamApiType::OpenGl),
                        RenderParam::InitParams(OpenGLInitParams {
                            get_proc_address,
                            ctx: LoaderPtr(&raw const loader as *const c_void),
                        }),
                    ])
                    .expect("create mpv render context");
                let weak = weak.clone();
                ctx.set_update_callback(move || {
                    let _ = weak.upgrade_in_event_loop(|ui| ui.window().request_redraw());
                });
                context = Some(ctx);
                if let Some(url) = &separate_audio {
                    mpv.command("change-list", &["audio-files", "append", url])
                        .expect("add audio");
                }
                mpv.command("loadfile", &[&video, "replace"])
                    .expect("loadfile");
            }
            RenderingState::BeforeRendering => {
                if let (Some(ctx), Some(ui)) = (&context, weak.upgrade()) {
                    let new_frame =
                        ctx.update().unwrap_or(0) & libmpv2::render::mpv_render_update::Frame != 0;
                    let size = ui.window().size();
                    ctx.render::<LoaderPtr>(0, size.width as i32, size.height as i32, true)
                        .expect("render");
                    if new_frame {
                        draw_count.set(draw_count.get() + 1);
                    }
                }
            }
            RenderingState::AfterRendering => {}
            RenderingState::RenderingTeardown => context = None,
            _ => {}
        })
        .expect("rendering notifier");

    let started = Instant::now();
    let weak = ui.as_weak();
    let mut ticks = 0u64;
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(100),
        move || {
            ticks += 1;
            let mut finished = started.elapsed() > Duration::from_secs(limit);
            while let Some(event) = mpv.wait_event(0.0) {
                match event {
                    Ok(Event::EndFile(reason)) => {
                        println!("end of file, reason {reason}");
                        finished = true;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        println!("mpv error: {e}");
                        finished = true;
                    }
                }
            }
            if finished || ticks.is_multiple_of(50) {
                println!("{}", stats(mpv, rendered.get(), started));
            }
            if let Some(ui) = weak.upgrade() {
                // Ticking label: shows the UI is still responsive.
                ui.set_status(format!("UI alive: {:.1}s", started.elapsed().as_secs_f32()).into());
            }
            if finished {
                let _ = slint::quit_event_loop();
            }
        },
    );

    ui.run().expect("run");
    println!("clean exit");
}
