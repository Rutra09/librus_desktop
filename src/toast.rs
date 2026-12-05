//! In-app toasts, drawn by Slint instead of by the shell.
//!
//! A Windows toast is a system surface: acrylic, a fixed two-line layout, the
//! app's name in the header and the system accent colour. It cannot carry this
//! app's type or its colour language, so a new grade lands looking like a
//! generic Windows alert. This draws the card with the same theme as the
//! window, slides it in from the right edge of the work area, and takes it away
//! on its own.
//!
//! The window is created once and then reused: an always-on-top HWND costs
//! nothing while hidden (Slint skips the render pass) and re-creating one per
//! toast would mean paying for a window class, a paint and a DWM transition
//! every time.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Timer, TimerMode};

use librus_front::platform;

use crate::ToastPopup;

/// Slide-in. Short enough to feel like it was already there.
const SLIDE_IN: Duration = Duration::from_millis(200);
/// Slide-out. Faster: leaving should not be something you watch.
const SLIDE_OUT: Duration = Duration::from_millis(160);
/// How long a toast sits still before it leaves. Two lines of text and a
/// glance is about 3 s; anything under that is a flash.
const HOLD: Duration = Duration::from_millis(4000);
/// After the pointer leaves, the countdown restarts rather than resuming — a
/// toast that vanishes the instant you stop reading it is worse than none.
const AFTER_HOVER: Duration = Duration::from_millis(1500);

const TICK: Duration = Duration::from_millis(16);

/// Card geometry, in logical pixels. Must match `ui/app.slint`.
const CARD_WIDTH: f32 = 380.0;
const CARD_HEIGHT: f32 = 72.0;
const MARGIN: f32 = 16.0;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Grade = 0,
    Message = 1,
    /// A finished action — an export written, a file saved. Neutral accent
    /// rather than the green of an incoming message: it is not news, it is a
    /// receipt.
    Done = 2,
}

#[derive(Clone, Copy)]
enum Phase {
    Hidden,
    In(Instant),
    Hold(Instant),
    Out(Instant),
}

struct State {
    popup: Option<Rc<ToastPopup>>,
    dark: bool,
    phase: Phase,
    hovered: bool,
    /// Final resting position, physical pixels.
    target: (i32, i32),
    /// How far the card travels, physical pixels: its own width, so it starts
    /// fully outside the work area.
    span: i32,
}

impl Default for State {
    fn default() -> Self {
        Self {
            popup: None,
            dark: true,
            phase: Phase::Hidden,
            hovered: false,
            target: (0, 0),
            span: 0,
        }
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
    static TICKER: RefCell<Option<Timer>> = RefCell::new(None);
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

fn progress(start: Instant, total: Duration) -> f32 {
    let elapsed = start.elapsed().as_secs_f32();
    (elapsed / total.as_secs_f32().max(0.001)).clamp(0.0, 1.0)
}

/// Where the card rests: bottom-right of the work area of the monitor the
/// pointer is on, which is the monitor the user is actually looking at.
fn resting_place(scale: f32) -> ((i32, i32), i32) {
    let width = (CARD_WIDTH * scale).round() as i32;
    let height = (CARD_HEIGHT * scale).round() as i32;
    let margin = (MARGIN * scale).round() as i32;

    // Where the user is looking, not where the pointer happens to be parked.
    let area = platform::work_area_of_window(platform::foreground_hwnd()).or_else(|| {
        let (cx, cy) = platform::cursor_pos().unwrap_or((0, 0));
        platform::work_area_at(cx, cy)
    });
    let (left, top, right, bottom) = area.unwrap_or((0, 0, 1920, 1080));

    let x = (right - width - margin).max(left + margin);
    let y = (bottom - height - margin).max(top + margin);
    ((x, y), width)
}

fn place(popup: &ToastPopup, x: i32, y: i32) {
    popup
        .window()
        .set_position(slint::WindowPosition::Physical(slint::PhysicalPosition::new(x, y)));
}

/// Create the window on first use and strip it out of the taskbar and the
/// focus chain. Everything here happens before the first frame the user sees.
fn ensure_popup(state: &mut State) -> Option<Rc<ToastPopup>> {
    if let Some(popup) = &state.popup {
        return Some(popup.clone());
    }

    let popup = match ToastPopup::new() {
        Ok(p) => {
            p.set_dark(state.dark);
            p
        }
        Err(e) => {
            log::warn!("toast: could not create the window: {e}");
            return None;
        }
    };

    // Style it before it is ever visible. If the handle is not realised yet,
    // force one off-screen round trip and style it there.
    let mut raw = platform::hwnd_of(popup.window());
    if raw.is_none() {
        place(&popup, -32000, -32000);
        let _ = popup.show();
        raw = platform::hwnd_of(popup.window());
        let _ = popup.hide();
    }
    if let Some(raw) = raw {
        platform::make_no_activate(raw);
        platform::apply_round_corners(raw);
    }

    // Wired here rather than in `install` so the very first toast — which may
    // arrive before the startup timer that pre-creates the window — is already
    // clickable and already pauses on hover.
    popup.on_dismiss(|| dismiss());
    popup.on_hover_changed(|hovered| {
        STATE.with(|slot| {
            if let Ok(mut state) = slot.try_borrow_mut() {
                state.hovered = hovered;
                if !hovered {
                    if let Phase::Hold(_) = state.phase {
                        state.phase = Phase::Hold(Instant::now() + AFTER_HOVER);
                    }
                }
            }
        });
    });

    let popup = Rc::new(popup);
    state.popup = Some(popup.clone());
    Some(popup)
}

fn start_ticker() {
    TICKER.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot.is_some() {
            return;
        }
        let timer = Timer::default();
        timer.start(TimerMode::Repeated, TICK, || {
            STATE.with(|state| {
                let mut state = match state.try_borrow_mut() {
                    Ok(s) => s,
                    Err(_) => return,
                };
                step(&mut state);
            });
        });
        *slot = Some(timer);
    });
}

fn stop_ticker() {
    TICKER.with(|slot| {
        if let Some(timer) = slot.borrow_mut().take() {
            timer.stop();
        }
    });
}

/// One frame of the state machine.
fn step(state: &mut State) {
    let Some(popup) = state.popup.clone() else {
        stop_ticker();
        return;
    };

    match state.phase {
        Phase::Hidden => {
            let _ = popup.hide();
            stop_ticker();
        }
        Phase::In(start) => {
            let t = progress(start, SLIDE_IN);
            let x = state.target.0 + (state.span as f32 * (1.0 - ease_out(t))) as i32;
            place(&popup, x, state.target.1);
            if t >= 1.0 {
                state.phase = Phase::Hold(Instant::now() + HOLD);
            }
        }
        Phase::Hold(deadline) => {
            place(&popup, state.target.0, state.target.1);
            if !state.hovered && Instant::now() >= deadline {
                leave(state);
            }
        }
        Phase::Out(start) => {
            let t = progress(start, SLIDE_OUT);
            let x = state.target.0 + (state.span as f32 * ease_out(t)) as i32;
            place(&popup, x, state.target.1);
            if t >= 1.0 {
                let _ = popup.hide();
                state.phase = Phase::Hidden;
                stop_ticker();
            }
        }
    }
}

fn leave(state: &mut State) {
    if matches!(state.phase, Phase::Out(_) | Phase::Hidden) {
        return;
    }
    state.phase = Phase::Out(Instant::now());
    start_ticker();
}

/// Show a card. Replaces whatever is on screen: two notifications racing each
/// other in the same corner is worse than the newer one winning.
pub fn show(kind: Kind, heading: &str, body: &str) {
    STATE.with(|slot| {
        let mut state = match slot.try_borrow_mut() {
            Ok(s) => s,
            Err(_) => return,
        };

        let Some(popup) = ensure_popup(&mut state) else {
            return;
        };

        popup.set_kind(kind as i32);
        popup.set_heading(heading.into());
        popup.set_body(body.into());

        let scale = popup.window().scale_factor().max(0.5);
        let (target, width) = resting_place(scale);
        state.target = target;
        state.span = width + (MARGIN * scale).round() as i32;
        state.hovered = false;
        state.phase = Phase::In(Instant::now());

        // Start outside the edge, then let the ticker walk it in.
        place(&popup, target.0 + state.span, target.1);
        if let Err(e) = popup.show() {
            log::warn!("toast: could not show the card: {e}");
        }
        // `show()` realises the handle on the first call, so the styles have to
        // be re-applied here as well; they are idempotent.
        if let Some(raw) = platform::hwnd_of(popup.window()) {
            platform::make_no_activate(raw);
            platform::apply_round_corners(raw);
        }

        start_ticker();
    });
}

/// Dismiss immediately, with the same slide as the timeout.
pub fn dismiss() {
    STATE.with(|slot| {
        if let Ok(mut state) = slot.try_borrow_mut() {
            leave(&mut state);
        }
    });
}

/// Pre-create the window so the first toast does not pay for it.
///
/// Purely an optimisation: `show` creates the window itself if this was never
/// called, which is why the callbacks are wired at creation and not here.
/// The toast window carries its own copy of the palette; keep it in step.
pub fn set_dark(dark: bool) {
    STATE.with(|slot| {
        if let Ok(mut state) = slot.try_borrow_mut() {
            state.dark = dark;
            if let Some(popup) = &state.popup {
                popup.set_dark(dark);
            }
        }
    });
}

pub fn install() {
    STATE.with(|slot| {
        if let Ok(mut state) = slot.try_borrow_mut() {
            let _ = ensure_popup(&mut state);
        }
    });
}

/// Layout check without a real refresh: `LIBRUS_SHOW_TOAST=1` fires a sample
/// card a couple of seconds after start. Debug builds only, same idea as the
/// tray's `LIBRUS_SHOW_FLYOUT`.
#[cfg(debug_assertions)]
pub fn debug_show_sample() {
    if std::env::var_os("LIBRUS_SHOW_TOAST").is_none() {
        return;
    }
    slint::Timer::single_shot(Duration::from_millis(2600), || {
        show(
            Kind::Grade,
            "Nowa ocena",
            "Matematyka 5  ·  Fizyka 4+  ·  Historia 3",
        );
    });
}
