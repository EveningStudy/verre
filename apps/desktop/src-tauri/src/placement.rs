//! Remembers where the main window was and how large, and puts it back there on the next start.

use std::sync::{Arc, Weak};
use std::time::Duration;

use tauri::{LogicalSize, Monitor, PhysicalPosition, WebviewWindow, WindowEvent};
use tokio::sync::Notify;
use verre_core::{home::WindowPlacement, Core};

pub(crate) const DEFAULT_SIZE: (f64, f64) = (1280.0, 820.0);

/// Moving, resizing and maximizing each send a run of events, some of them before the window
/// knows its new state, so it is read once they stop.
const SETTLED: Duration = Duration::from_millis(500);

/// How much of the strip the window is dragged by has to be on a screen, in logical pixels.
const GRIP_WIDTH: f64 = 100.0;
const GRIP_HEIGHT: f64 = 32.0;

/// A screen without its taskbar or menu bar. Positions are physical pixels on Windows, where
/// screens of different scales share one physical desktop, and logical ones elsewhere. Sizes of
/// windows are logical everywhere; `scale` converts them to the units of positions.
#[derive(Clone, Copy)]
struct Screen {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
}

impl Screen {
    fn new(monitor: &Monitor) -> Self {
        let area = monitor.work_area();
        let unit = position_unit(monitor.scale_factor());
        Self {
            x: f64::from(area.position.x) / unit,
            y: f64::from(area.position.y) / unit,
            width: f64::from(area.size.width) / unit,
            height: f64::from(area.size.height) / unit,
            scale: monitor.scale_factor() / unit,
        }
    }

    fn holds_grip(&self, placement: &WindowPlacement) -> bool {
        let left = placement.x.max(self.x);
        let right = (placement.x + placement.width * self.scale).min(self.x + self.width);
        let grip = GRIP_HEIGHT * self.scale;
        right - left >= GRIP_WIDTH * self.scale
            && placement.y >= self.y - grip / 2.0
            && placement.y + grip <= self.y + self.height
    }

    fn fits(&self, placement: &WindowPlacement) -> bool {
        placement.width * self.scale <= self.width && placement.height * self.scale <= self.height
    }

    fn center(&self, (width, height): (f64, f64)) -> WindowPlacement {
        let width = width.min(self.width / self.scale);
        let height = height.min(self.height / self.scale);
        WindowPlacement {
            x: (self.x + (self.width - width * self.scale) / 2.0).round(),
            y: (self.y + (self.height - height * self.scale) / 2.0).round(),
            width,
            height,
            maximized: false,
        }
    }
}

fn position_unit(scale_factor: f64) -> f64 {
    if cfg!(target_os = "windows") {
        1.0
    } else {
        scale_factor
    }
}

/// The placement itself while one of `screens` can show it, otherwise the same window centered on
/// the screen that holds it or, when none does, on the first.
fn on_screen(placement: &WindowPlacement, screens: &[Screen]) -> Option<WindowPlacement> {
    let holder = screens.iter().find(|screen| screen.holds_grip(placement));
    if holder.is_some_and(|screen| screen.fits(placement)) {
        return Some(placement.clone());
    }
    Some(WindowPlacement {
        maximized: placement.maximized,
        ..holder
            .or(screens.first())?
            .center((placement.width, placement.height))
    })
}

/// Puts the still hidden window where it was.
pub(crate) fn restore(window: &WebviewWindow, core: &Weak<Core>) {
    let Some(saved) = core.upgrade().and_then(|core| core.home.window()) else {
        return;
    };
    let primary = window.primary_monitor().ok().flatten();
    let others = window.available_monitors().unwrap_or_default();
    let screens: Vec<_> = primary.iter().chain(&others).map(Screen::new).collect();
    let Some(placement) = on_screen(&saved, &screens) else {
        return;
    };
    #[cfg(target_os = "windows")]
    let position = PhysicalPosition::new(placement.x, placement.y);
    #[cfg(not(target_os = "windows"))]
    let position = tauri::LogicalPosition::new(placement.x, placement.y);
    let _ = window.set_position(position);
    let _ = window.set_size(LogicalSize::new(placement.width, placement.height));
    if placement.maximized {
        let _ = window.maximize();
    }
}

pub(crate) fn remember(window: &WebviewWindow, core: Weak<Core>) {
    let changed = Arc::new(Notify::new());
    window.on_window_event({
        let window = window.clone();
        let core = core.clone();
        let changed = Arc::clone(&changed);
        move |event| match event {
            WindowEvent::Moved(_) | WindowEvent::Resized(_) => changed.notify_one(),
            WindowEvent::CloseRequested { .. } => save(&window, &core),
            _ => {}
        }
    });
    let window = window.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            changed.notified().await;
            while tokio::time::timeout(SETTLED, changed.notified())
                .await
                .is_ok()
            {}
            save(&window, &core);
        }
    });
}

fn save(window: &WebviewWindow, core: &Weak<Core>) {
    let Some(core) = core.upgrade() else {
        return;
    };
    if let Some(placement) = current(window, core.home.window()) {
        if let Err(error) = core.home.set_window(placement) {
            eprintln!("Could not remember the window's place: {error:?}");
        }
    }
}

/// Where the window is, or for a maximized one where it goes when it is restored. Nothing while it
/// is minimized or full screen, which it does not come back as.
fn current(window: &WebviewWindow, previous: Option<WindowPlacement>) -> Option<WindowPlacement> {
    if window.is_minimized().ok()? || window.is_fullscreen().ok()? {
        return None;
    }
    if window.is_maximized().ok()? {
        let screen = Screen::new(&window.current_monitor().ok()??);
        let restored = match previous {
            Some(previous) => on_screen(&previous, &[screen])?,
            None => screen.center(DEFAULT_SIZE),
        };
        return Some(WindowPlacement {
            maximized: true,
            ..restored
        });
    }
    let scale = window.scale_factor().ok()?;
    let position: PhysicalPosition<i32> = window.outer_position().ok()?;
    let size = window.inner_size().ok()?.to_logical::<f64>(scale);
    Some(WindowPlacement {
        x: f64::from(position.x) / position_unit(scale),
        y: f64::from(position.y) / position_unit(scale),
        width: size.width,
        height: size.height,
        maximized: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIMARY: Screen = Screen {
        x: 0.0,
        y: 0.0,
        width: 1920.0,
        height: 1032.0,
        scale: 1.0,
    };
    const LEFT: Screen = Screen {
        x: -2560.0,
        y: 0.0,
        width: 2560.0,
        height: 1528.0,
        scale: 1.5,
    };

    fn at(x: f64, y: f64, width: f64, height: f64) -> WindowPlacement {
        WindowPlacement {
            x,
            y,
            width,
            height,
            maximized: false,
        }
    }

    #[test]
    fn a_window_that_can_be_reached_stays_where_it_was() {
        for placement in [
            at(300.0, 100.0, 1280.0, 820.0),
            at(-2400.0, 60.0, 1500.0, 900.0),
            // Half of the screen, with the invisible resize border outside it.
            at(-7.0, 0.0, 960.0, 1024.0),
            // Across both screens, and partly below the screen.
            at(-400.0, 200.0, 1280.0, 820.0),
            at(1700.0, 900.0, 1280.0, 820.0),
        ] {
            assert_eq!(
                on_screen(&placement, &[PRIMARY, LEFT]),
                Some(placement.clone())
            );
        }
    }

    #[test]
    fn a_window_out_of_reach_is_centered_on_the_first_screen() {
        let centered = at(320.0, 106.0, 1280.0, 820.0);
        for (x, y) in [
            (-2400.0, 60.0),
            (1850.0, 100.0),
            (300.0, 1010.0),
            (300.0, -200.0),
        ] {
            assert_eq!(
                on_screen(&at(x, y, 1280.0, 820.0), &[PRIMARY]),
                Some(centered.clone())
            );
        }
        assert_eq!(on_screen(&centered, &[]), None);
    }

    #[test]
    fn a_window_larger_than_its_screen_shrinks_to_it() {
        assert_eq!(
            on_screen(&at(20.0, 20.0, 2400.0, 1300.0), &[LEFT, PRIMARY]),
            Some(at(0.0, 0.0, 1920.0, 1032.0))
        );
        let maximized = WindowPlacement {
            maximized: true,
            ..at(-2500.0, 20.0, 2000.0, 1000.0)
        };
        let shrunk = on_screen(&maximized, &[PRIMARY, LEFT]).unwrap();
        assert!(shrunk.maximized);
        assert_eq!((shrunk.x, shrunk.y), (-2560.0, 14.0));
        assert_eq!((shrunk.width.round(), shrunk.height), (1707.0, 1000.0));
    }
}
