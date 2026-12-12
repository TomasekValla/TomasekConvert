#![cfg_attr(not(windows), allow(dead_code))]
//! Ikona v oznamovací oblasti Windows (tray) + obnovení skrytého okna.
//! Okno se ukazuje přímo přes Win32, takže funguje i když egui zrovna nekreslí (okno je skryté).
use std::sync::mpsc::Sender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMsg {
    Show,
    Quit,
}

/// Umí tahle platforma ikonu v oznamovací oblasti?
pub fn supported() -> bool {
    cfg!(windows)
}

#[cfg(windows)]
pub struct Tray {
    _icon: tray_icon::TrayIcon,
}

#[cfg(not(windows))]
pub struct Tray;

/// Zobrazí a přivede do popředí hlavní okno (nalezne ho podle názvu).
#[cfg(windows)]
pub fn show_window() {
    use windows::{
        core::{w, PCWSTR},
        Win32::UI::WindowsAndMessaging::{FindWindowW, SetForegroundWindow, ShowWindow, SW_RESTORE, SW_SHOW},
    };
    unsafe {
        // 3.0 UI: "TomasekConvert 3"; the classic UI (--classic): "TomasekConvert"
        let hwnd = FindWindowW(PCWSTR::null(), w!("TomasekConvert 3"))
            .or_else(|_| FindWindowW(PCWSTR::null(), w!("TomasekConvert")));
        if let Ok(hwnd) = hwnd {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

#[cfg(not(windows))]
pub fn show_window() {}

/// Lets the process `pid` take the foreground (it brings its own window up after a hand-over).
#[cfg(windows)]
pub fn allow_foreground(pid: u32) {
    unsafe {
        let _ = windows::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(pid);
    }
}

#[cfg(not(windows))]
pub fn allow_foreground(_pid: u32) {}

/// The 2.x app: tray clicks go to the egui app as messages.
pub fn create(ctx: egui::Context, tx: Sender<TrayMsg>) -> Option<Tray> {
    let (c, t) = (ctx.clone(), tx.clone());
    create_with(
        move || {
            show_window();
            let _ = t.send(TrayMsg::Show);
            c.request_repaint();
        },
        move || {
            show_window();
            let _ = tx.send(TrayMsg::Quit);
            ctx.request_repaint();
        },
    )
}

/// Tray icon with "Open" (also a left click / double click) and "Quit"; the callbacks may run on any thread.
#[cfg(windows)]
pub fn create_with(
    on_show: impl Fn() + Send + Sync + 'static,
    on_quit: impl Fn() + Send + Sync + 'static,
) -> Option<Tray> {
    use tray_icon::{
        menu::{Menu, MenuEvent, MenuItem},
        Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent,
    };
    let (rgba, w, h) = crate::appicon::rgba();
    let icon = Icon::from_rgba(rgba, w, h).ok()?;
    let menu = Menu::new();
    let open = MenuItem::new(tr!("Otevřít TomasekConvert", "Open TomasekConvert"), true, None);
    let quit = MenuItem::new(tr!("Ukončit", "Quit"), true, None);
    menu.append(&open).ok()?;
    menu.append(&quit).ok()?;
    let open_id = open.id().clone();
    let quit_id = quit.id().clone();
    let tray = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("TomasekConvert 3")
        .with_icon(icon)
        .build()
        .ok()?;
    let on_show = std::sync::Arc::new(on_show);
    {
        let on_show = on_show.clone();
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| match e {
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. }
            | TrayIconEvent::DoubleClick { .. } => on_show(),
            _ => {}
        }));
    }
    MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
        if e.id == open_id {
            on_show();
        } else if e.id == quit_id {
            on_quit();
        }
    }));
    Some(Tray { _icon: tray })
}

#[cfg(not(windows))]
pub fn create_with(
    _on_show: impl Fn() + Send + Sync + 'static,
    _on_quit: impl Fn() + Send + Sync + 'static,
) -> Option<Tray> {
    None
}
