// Release builds are GUI programs without a console window.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::sync::Arc;

use gpui::{AppContext as _, Bounds, WindowBounds, WindowOptions, px, size};
use gpui_component::{Root, TitleBar};
use gsql::{
    store::Store,
    ui::{self, Workspace},
};

fn main() -> anyhow::Result<()> {
    let data = ui::data_dir();
    std::fs::create_dir_all(&data)?;
    let store = Arc::new(Store::open(&data.join("gsql.db"))?);

    gpui_platform::application().with_assets(gpui_kit_assets::AllAssets).run(move |cx| {
        gpui_component::init(cx);
        let keymap_problem = ui::keymap::load(cx);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1280.), px(800.)), cx))),
            window_min_size: Some(size(px(640.), px(400.))),
            ..TitleBar::window_options()
        };
        let window = cx.open_window(options, |window, cx| {
            window.set_window_title("GSql");
            let workspace = cx.new(|cx| Workspace::new(store, window, cx));
            if let Some(problem) = keymap_problem {
                workspace.update(cx, |w, cx| w.report(format!("keymap.json: {problem}"), window, cx));
            }
            cx.new(|cx| Root::new(workspace, window, cx))
        });
        cx.spawn(async move |cx| {
            // Without a window the process would keep running invisibly.
            if let Err(e) = window.await {
                eprintln!("failed to open the main window: {e:#}");
                std::process::exit(1);
            }
            cx.update(|cx| cx.activate(true));
        })
        .detach();
    });
    Ok(())
}
