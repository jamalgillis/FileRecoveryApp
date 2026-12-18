//! Placeholder window that proves the GPUI stack builds. The real UI is Phase 3.

use gpui_macos::{gpui_kit::*, *};

struct Placeholder;

impl Render for Placeholder {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.macos().background)
            .child(title_bar("File Recovery", cx))
    }
}

fn main() {
    application()
        .with_assets(NativeAssets::new(gpui_kit::assets::AllAssets))
        .run(|cx| {
            gpui_macos::init(cx);
            gpui_macos::open_window(
                gpui_macos::window_options("File Recovery", cx),
                cx,
                |_, cx| cx.new(|_| Placeholder),
            )
            .expect("open window");
            cx.activate(true);
        });
}
