//! Notification-area icon and the flyout next to it.
//!
//! Cost model, because "must not eat resources" was the requirement:
//!
//! * The icon is event-driven — Win32 delivers clicks, we do nothing in between.
//! * The flyout is a second Slint window that is only *painted* while visible.
//!   Slint skips the render pass for hidden windows, so a closed flyout costs a
//!   hidden HWND and nothing else.
//! * The countdown is arithmetic on a `NaiveDateTime` we already have from the
//!   route lookup. One timer tick every 20 s, and the tooltip is only rewritten
//!   when its text actually changes.
//! * No polling of the foreground window: the flyout hides on `WM_KILLFOCUS`
//!   (see `platform::on_focus_lost`).

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use chrono::{Local, NaiveDateTime};
use slint::{ComponentHandle, Timer, TimerMode};

use librus_front::platform;

use crate::{MainWindow, TrayPopup};

/// Everything the tray shows. Written by the fetches, read by the ticker.
#[derive(Clone, Default)]
pub struct TrayInfo {
    /// "07:25" — the clock time the route says we have to leave.
    pub departure_clock: String,
    /// The same moment as a real datetime, so the countdown is local arithmetic.
    pub departure_at: Option<NaiveDateTime>,
    /// "516 → 509"
    pub lines: String,
    /// "27 min" — travel time, the only part of the route description worth a
    /// line in a 348 px flyout.
    pub duration: String,
    /// "Dojazd na 08:00 (WF)"
    pub summary: String,
    /// "Dziś · 08:00 WF"
    pub lesson: String,
    pub unread: i32,
    /// Why there is no route, when there isn't one.
    pub status: String,
}

static INFO: OnceLock<Mutex<TrayInfo>> = OnceLock::new();

fn info() -> &'static Mutex<TrayInfo> {
    INFO.get_or_init(|| Mutex::new(TrayInfo::default()))
}

/// Update the tray model from a fetch. Never blocks: the lock is held for a
/// struct copy, never across a request.
pub fn update(f: impl FnOnce(&mut TrayInfo)) {
    if let Ok(mut guard) = info().lock() {
        f(&mut guard);
    }
}

fn snapshot() -> TrayInfo {
    info().lock().map(|g| g.clone()).unwrap_or_default()
}

/// "za 12 min" / "za 1 h 05 min" / "teraz".
pub fn countdown_text(at: Option<NaiveDateTime>) -> String {
    let Some(at) = at else {
        return String::new();
    };
    let minutes = (at - Local::now().naive_local()).num_minutes();
    if minutes <= 0 {
        "teraz".to_string()
    } else if minutes < 60 {
        format!("za {} min", minutes)
    } else {
        format!("za {} h {:02} min", minutes / 60, minutes % 60)
    }
}

/// Single-line tooltip. Windows truncates at 127 chars and renders no newlines,
/// so the pieces are joined with a middle dot.
fn tooltip_text(data: &TrayInfo) -> String {
    let mut parts: Vec<String> = Vec::new();

    if !data.departure_clock.is_empty() {
        let countdown = countdown_text(data.departure_at);
        if countdown.is_empty() {
            parts.push(format!("Wyjście {}", data.departure_clock));
        } else {
            parts.push(format!("Wyjście {} ({})", data.departure_clock, countdown));
        }
    } else if !data.status.is_empty() {
        parts.push(data.status.clone());
    }

    if data.unread > 0 {
        parts.push(format!("{} nowe wiad.", data.unread));
    }

    if parts.is_empty() {
        "Librus Desktop".to_string()
    } else {
        format!("Librus · {}", parts.join(" · "))
    }
}

/// The tray icon plus its flyout. Must be created and dropped on the UI thread;
/// keep it alive for as long as the icon should exist.
pub struct Tray {
    icon: Rc<RefCell<Option<tray_icon::TrayIcon>>>,
    popup: TrayPopup,
    /// Kept so the ticker stops when the tray is dropped.
    _ticker: Timer,
}

impl Tray {
    /// Build the icon, the menu and the flyout. Returns `None` if the shell
    /// refuses the icon (no taskbar, some remote sessions) — the app still works.
    pub fn new(
        main: &MainWindow,
        on_refresh: impl Fn() + Send + Sync + 'static,
        on_quit: impl Fn() + Send + Sync + 'static,
    ) -> Option<Tray> {
        use tray_icon::menu::{Menu, MenuItem, PredefinedMenuItem};

        let popup = TrayPopup::new().ok()?;
        popup.set_dark(dark_now());
        if let Some(raw) = platform::hwnd_of(popup.window()) {
            platform::apply_round_corners(raw);
        }

        let icon_image = load_icon()?;

        let open_item = MenuItem::with_id("open", "Otwórz Librus", true, None);
        let refresh_item = MenuItem::with_id("refresh", "Odśwież dane", true, None);
        let quit_item = MenuItem::with_id("quit", "Zakończ", true, None);

        let menu = Menu::new();
        let _ = menu.append(&open_item);
        let _ = menu.append(&PredefinedMenuItem::separator());
        let _ = menu.append(&refresh_item);
        let _ = menu.append(&quit_item);

        let icon = tray_icon::TrayIconBuilder::new()
            .with_icon(icon_image)
            .with_tooltip("Librus Desktop")
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| log::warn!("tray: could not create the icon: {e}"))
            .ok()?;

        let icon_slot: Rc<RefCell<Option<tray_icon::TrayIcon>>> = Rc::new(RefCell::new(Some(icon)));

        let visible = Arc::new(AtomicBool::new(false));
        let last_hide: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));

        // Layout harness: with LIBRUS_SHOW_FLYOUT the flyout must survive the
        // main window taking focus, otherwise there is nothing to look at.
        let debug_flyout =
            cfg!(debug_assertions) && std::env::var_os("LIBRUS_SHOW_FLYOUT").is_some();

        let popup_weak = popup.as_weak();
        let main_weak = main.as_weak();
        let scale = main.window().scale_factor();

        // The callbacks are needed by the flyout *and* by the context menu, so
        // they live behind an Arc instead of being moved into the first closure.
        let on_refresh: Arc<dyn Fn() + Send + Sync> = Arc::new(on_refresh);
        let on_quit: Arc<dyn Fn() + Send + Sync> = Arc::new(on_quit);

        // ── Flyout dismissal ────────────────────────────────────────────────
        // Event-driven: the popup hides itself when the OS takes focus away,
        // which covers clicking anywhere else, Alt-Tab and the tray icon.
        {
            let popup_weak = popup_weak.clone();
            let visible = visible.clone();
            let last_hide = last_hide.clone();
            if !debug_flyout {
                if let Some(raw) = platform::hwnd_of(popup.window()) {
                    platform::on_focus_lost(raw, move || {
                        if let Some(popup) = popup_weak.upgrade() {
                            let _ = popup.hide();
                        }
                        visible.store(false, Ordering::Relaxed);
                        if let Ok(mut guard) = last_hide.lock() {
                            *guard = Some(Instant::now());
                        }
                    });
                }
            }
        }

        // ── Flyout buttons ──────────────────────────────────────────────────
        {
            let popup_weak = popup_weak.clone();
            let main_weak = main_weak.clone();
            let visible = visible.clone();
            popup.on_open_app(move || {
                if let Some(popup) = popup_weak.upgrade() {
                    let _ = popup.hide();
                }
                visible.store(false, Ordering::Relaxed);
                if let Some(main) = main_weak.upgrade() {
                    let _ = main.show();
                    main.window().set_minimized(false);
                    librus_front::platform::install_when_ready(main.as_weak());
                    main.window().request_redraw();
                }
            });
        }

        {
            let on_refresh = on_refresh.clone();
            let popup_weak = popup_weak.clone();
            let visible = visible.clone();
            popup.on_refresh(move || {
                if let Some(popup) = popup_weak.upgrade() {
                    let _ = popup.hide();
                }
                visible.store(false, Ordering::Relaxed);
                on_refresh();
            });
        }

        {
            let on_quit = on_quit.clone();
            popup.on_quit(move || {
                on_quit();
            });
        }

        // ── Tray clicks ─────────────────────────────────────────────────────
        // A dedicated thread drains the tray-icon channel; every UI touch goes
        // back through the event loop.
        {
            let popup_weak = popup_weak.clone();
            let main_weak = main_weak.clone();
            let visible = visible.clone();
            let last_hide = last_hide.clone();
            std::thread::Builder::new()
                .name("tray-events".into())
                .spawn(move || {
                    use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

                    while let Ok(event) = TrayIconEvent::receiver().recv() {
                        match event {
                            TrayIconEvent::Click {
                                button: MouseButton::Left,
                                button_state: MouseButtonState::Up,
                                position,
                                ..
                            } => {
                                // The click that dismissed the flyout (via the
                                // focus change) must not immediately re-open it.
                                let just_hid = last_hide
                                    .lock()
                                    .ok()
                                    .and_then(|g| *g)
                                    .map(|t| t.elapsed() < Duration::from_millis(400))
                                    .unwrap_or(false);

                                if visible.load(Ordering::Relaxed) || just_hid {
                                    continue;
                                }

                                let (x, y) = flyout_origin(position.x as i32, position.y as i32, scale);
                                let popup_weak = popup_weak.clone();
                                let visible = visible.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(popup) = popup_weak.upgrade() {
                                        popup.window().set_position(
                                            slint::WindowPosition::Physical(
                                                slint::PhysicalPosition::new(x, y),
                                            ),
                                        );
                                        let _ = popup.show();
                                        // The HWND exists only now, so the
                                        // rounded-corner attribute has to be
                                        // applied after the first show.
                                        if let Some(raw) = platform::hwnd_of(popup.window()) {
                                            platform::apply_round_corners(raw);
                                        }
                                        visible.store(true, Ordering::Relaxed);
                                    }
                                });
                            }
                            TrayIconEvent::DoubleClick {
                                button: MouseButton::Left,
                                ..
                            } => {
                                let main_weak = main_weak.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(main) = main_weak.upgrade() {
                                        let _ = main.show();
                                        main.window().set_minimized(false);
                                        librus_front::platform::install_when_ready(main.as_weak());
                                    }
                                });
                            }
                            _ => {}
                        }
                    }
                })
                .ok();
        }

        // ── Context menu ────────────────────────────────────────────────────
        {
            let main_weak = main_weak.clone();
            let on_refresh = on_refresh.clone();
            let on_quit = on_quit.clone();
            std::thread::Builder::new()
                .name("tray-menu".into())
                .spawn(move || {
                    while let Ok(event) = tray_icon::menu::MenuEvent::receiver().recv() {
                        match event.id.0.as_str() {
                            "open" => {
                                let main_weak = main_weak.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(main) = main_weak.upgrade() {
                                        let _ = main.show();
                                        main.window().set_minimized(false);
                                        librus_front::platform::install_when_ready(main.as_weak());
                                    }
                                });
                            }
                            "refresh" => on_refresh(),
                            "quit" => {
                                on_quit();
                                break;
                            }
                            _ => {}
                        }
                    }
                })
                .ok();
        }

        // ── Ticker ──────────────────────────────────────────────────────────
        // Recomputes the countdown and pushes it to the tooltip and the flyout.
        // The tooltip is only rewritten when its text changes, which keeps the
        // shell out of the loop on quiet minutes.
        let ticker = Timer::default();
        {
            let popup_weak = popup_weak.clone();
            let icon_slot = icon_slot.clone();
            let main_weak = main_weak.clone();
            let mut last_tooltip = String::new();
            ticker.start(TimerMode::Repeated, Duration::from_secs(20), move || {
                let data = snapshot();

                // Caption drag-to-restore and Win+Up maximise the window behind
                // our back; keep the title bar's restore glyph honest.
                if let Some(main) = main_weak.upgrade() {
                    let maximized = main.window().is_maximized();
                    if main.get_is_maximized() != maximized {
                        main.set_is_maximized(maximized);
                    }
                }

                let text = tooltip_text(&data);
                if text != last_tooltip {
                    last_tooltip = text.clone();
                    if let Some(icon) = icon_slot.borrow().as_ref() {
                        let _ = icon.set_tooltip(Some(text.as_str()));
                    }
                }

                if let Some(popup) = popup_weak.upgrade() {
                    push_to_popup(&popup, &data);
                }
            });
        }

        Some(Tray {
            icon: icon_slot,
            popup,
            _ticker: ticker,
        })
    }

    /// Push the current model into the icon immediately (after a refresh).
    pub fn refresh_now(&self) {
        let data = snapshot();
        if let Some(icon) = self.icon.borrow().as_ref() {
            let _ = icon.set_tooltip(Some(tooltip_text(&data).as_str()));
        }
        push_to_popup(&self.popup, &data);
    }
}

thread_local! {
    /// The live tray. Kept on the UI thread because the Win32 handle inside it
    /// is thread-affine; `refresh_now` is the only way other tasks touch it.
    static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

/// Theme for windows that are not the main one. Slint globals live per window,
/// so the flyout and the toast each need to be told.
static DARK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

fn dark_now() -> bool {
    DARK.load(std::sync::atomic::Ordering::Relaxed)
}

pub fn set_dark(dark: bool) {
    DARK.store(dark, std::sync::atomic::Ordering::Relaxed);
    let _ = slint::invoke_from_event_loop(move || {
        TRAY.with(|slot| {
            if let Some(tray) = slot.borrow().as_ref() {
                tray.popup.set_dark(dark);
            }
        });
    });
}

/// Create the tray and keep it alive for the rest of the process.
pub fn install(
    main: &MainWindow,
    on_refresh: impl Fn() + Send + Sync + 'static,
    on_quit: impl Fn() + Send + Sync + 'static,
) -> bool {
    let tray = Tray::new(main, on_refresh, on_quit);
    let ok = tray.is_some();
    TRAY.with(|slot| *slot.borrow_mut() = tray);
    ok
}

/// Layout check without a mouse: shows the flyout at a fixed spot when
/// `LIBRUS_SHOW_FLYOUT` is set. Debug builds only.
#[cfg(debug_assertions)]
pub fn debug_show_flyout() {
    if std::env::var_os("LIBRUS_SHOW_FLYOUT").is_none() {
        return;
    }
    // After the main window has settled, so the capture shows the real thing.
    slint::Timer::single_shot(Duration::from_millis(2500), || {
        TRAY.with(|slot| {
            if let Some(tray) = slot.borrow().as_ref() {
                tray.popup.window().set_position(slint::WindowPosition::Physical(
                    slint::PhysicalPosition::new(120, 120),
                ));
                let _ = tray.popup.show();
            }
        });
    });
}

/// Re-render the tray from the shared model. Safe to call from any thread —
/// it hops to the UI thread itself.
pub fn refresh_now() {
    let _ = slint::invoke_from_event_loop(|| {
        TRAY.with(|slot| {
            if let Some(tray) = slot.borrow().as_ref() {
                tray.refresh_now();
            }
        });
    });
}

fn push_to_popup(popup: &TrayPopup, data: &TrayInfo) {
    popup.set_departure(data.departure_clock.as_str().into());
    popup.set_countdown(countdown_text(data.departure_at).as_str().into());
    popup.set_lines(data.lines.as_str().into());
    popup.set_duration(data.duration.as_str().into());
    popup.set_lesson(data.lesson.as_str().into());
    popup.set_unread(data.unread);
    popup.set_status(data.status.as_str().into());
}

/// Where to put the flyout so it sits above the notification area.
fn flyout_origin(cursor_x: i32, cursor_y: i32, scale: f32) -> (i32, i32) {
    let width = (344.0 * scale) as i32;
    let height = (306.0 * scale) as i32;
    let margin = (8.0 * scale) as i32;

    let mut x = cursor_x - width + (48.0 * scale) as i32;
    let mut y = cursor_y - height - margin;

    if let Some((left, top, right, bottom)) = platform::work_area_at(cursor_x, cursor_y) {
        x = x.clamp(left + margin, (right - width - margin).max(left + margin));
        y = y.clamp(top + margin, (bottom - height - margin).max(top + margin));
    }

    (x, y)
}

fn load_icon() -> Option<tray_icon::Icon> {
    let decoded = image::load_from_memory(include_bytes!("../icon.png")).ok()?;
    let resized = image::imageops::resize(
        &decoded.to_rgba8(),
        32,
        32,
        image::imageops::FilterType::Lanczos3,
    );
    let (width, height) = resized.dimensions();
    tray_icon::Icon::from_rgba(resized.into_raw(), width, height).ok()
}
