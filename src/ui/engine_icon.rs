//! The logo of each database engine, in a color that is readable on both themes.

use gpui::{Styled as _, rgb};
use gpui_component::Icon;

use crate::db::Engine;

thread_local! {
    /// Clones share the image; making it anew for every frame would copy it.
    static ICONS: [(Engine, Icon); 4] = Engine::ALL.map(|engine| (engine, load(engine)));
}

pub fn engine_icon(engine: Engine) -> Icon {
    ICONS.with(|icons| icons.iter().find(|(e, _)| *e == engine).map(|(_, icon)| icon.clone()).unwrap_or_default())
}

fn load(engine: Engine) -> Icon {
    let (svg, color): (&'static [u8], u32) = match engine {
        Engine::SqlServer => (include_bytes!("../../assets/engines/microsoftsqlserver.svg"), 0xE0484D),
        Engine::Postgres => (include_bytes!("../../assets/engines/postgresql.svg"), 0x5B8FD9),
        // Its second brand color, because the first one is nearly that of PostgreSQL.
        Engine::MySql => (include_bytes!("../../assets/engines/mysql.svg"), 0xE8912D),
        Engine::Oracle => (include_bytes!("../../assets/engines/oracle.svg"), 0xF0402F),
    };
    Icon::empty().data(svg).text_color(rgb(color))
}
