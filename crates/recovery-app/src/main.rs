//! The app. All recovery logic is in `recovery-core`; this only shows it.

mod format;
mod memory_disk;
mod preview;
mod quick_look;
mod results;
mod window;
mod work;

use std::path::PathBuf;

use gpui_macos::{NativeAssets, gpui_kit::*};
use window::MainWindow;

actions!(
    file_recovery,
    [
        Quit,
        OpenImage,
        CloseWindow,
        ToggleQuickLook,
        CloseQuickLook
    ]
);

fn main() {
    // An image can be given on the command line.
    let image = std::env::args_os().nth(1).map(PathBuf::from);
    application()
        .with_assets(NativeAssets::new(assets::AllAssets))
        .run(|cx| {
            gpui_macos::init(cx);
            cx.on_action(|_: &Quit, cx| cx.quit());
            cx.bind_keys([
                KeyBinding::new("cmd-q", Quit, None),
                KeyBinding::new("cmd-o", OpenImage, None),
                KeyBinding::new("cmd-w", CloseWindow, None),
                // Only in the list: elsewhere, space types or presses a button.
                KeyBinding::new("space", ToggleQuickLook, Some("DataTable")),
                KeyBinding::new("escape", CloseQuickLook, Some("DataTable")),
            ]);
            cx.set_menus([
                Menu::new("File Recovery").items([MenuItem::action("Quit File Recovery", Quit)]),
                Menu::new("File").items([
                    MenuItem::action("Open Image…", OpenImage),
                    MenuItem::action("Close Window", CloseWindow),
                ]),
            ]);
            // There is nothing to do without the window.
            cx.on_window_closed(|cx, _| cx.quit()).detach();
            let mut options = gpui_macos::window_options("File Recovery", cx);
            options.window_bounds = Some(WindowBounds::centered(size(px(1280.), px(760.)), cx));
            options.window_min_size = Some(size(px(860.), px(480.)));
            gpui_macos::open_window(options, cx, |window, cx| {
                cx.new(|cx| MainWindow::new(image, window, cx))
            })
            .expect("open window");
            cx.activate(true);
        });
}
