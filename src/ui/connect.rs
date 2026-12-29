//! The connect dialog.

use std::{
    cell::RefCell,
    time::{Duration, Instant},
};

use gpui::{prelude::*, *};
use gpui_component::{
    ActiveTheme as _, IconName, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputEvent, InputState},
    tab::{Tab, TabBar},
    v_flex,
};

use super::{engine_icon::engine_icon, palette};
use crate::{
    db::{
        self, Auth, ConnectOptions, Engine, Event, Opened,
        prerequisite::{self, Missing},
    },
    secrets,
    store::SavedConnection,
};

/// Wait for a pause in typing before looking whether the server exists.
const CHECK_DELAY: Duration = Duration::from_millis(400);

pub struct ConnectForm {
    /// The connection as it was when the form opened.
    initial: SavedConnection,
    name: Entity<InputState>,
    engine: Engine,
    server: Entity<InputState>,
    database: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    windows_auth: bool,
    encrypt: bool,
    trust_cert: bool,
    remember: bool,
    /// See `palette::TAGS`; 0 for none.
    color: u8,
    /// Colors of the other connections, and their names.
    taken: Vec<(u8, String)>,
    error: Option<SharedString>,
    /// Something this connection needs that is not on this computer.
    missing: Option<Missing>,
    check: Option<Task<()>>,
    attempt: Option<Attempt>,
    _subscriptions: Vec<Subscription>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Purpose {
    /// Keeps nothing but the outcome.
    Test,
    /// Hands the connection over when it works. The form stays open when it does not.
    Connect,
}

struct Attempt {
    purpose: Purpose,
    /// What was tried. The outcome says nothing about a form that was changed since.
    options: ConnectOptions,
    outcome: Option<Result<SharedString, SharedString>>,
    _task: Task<()>,
}

/// The user finished the form. The receiver closes the dialog, or calls `reject`.
pub struct ConnectRequest {
    pub connection: SavedConnection,
    pub options: ConnectOptions,
    pub remember: bool,
    /// The working connection, to be taken once. `None` when the user only wants to save.
    pub opened: RefCell<Option<Opened>>,
}

impl EventEmitter<ConnectRequest> for ConnectForm {}

/// Options for a saved connection. `None` when its password is not stored.
pub fn saved_options(saved: &SavedConnection) -> Option<ConnectOptions> {
    let auth = if saved.user.is_empty() && saved.engine == Engine::SqlServer {
        Auth::Windows
    } else {
        Auth::Sql { user: saved.user.clone(), password: secrets::load(saved.engine, &saved.server, &saved.user)? }
    };
    Some(ConnectOptions {
        engine: saved.engine,
        server: saved.server.clone(),
        database: saved.database.clone(),
        auth,
        encrypt: saved.encrypt,
        trust_cert: saved.trust_cert,
    })
}

impl ConnectForm {
    pub fn new(
        initial: SavedConnection,
        others: &[SavedConnection],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut input = |placeholder: &'static str, value: String, masked: bool| {
            cx.new(|cx| {
                InputState::new(window, cx).placeholder(placeholder).masked(masked).default_value(value)
            })
        };
        let stored = match initial.user.as_str() {
            "" => None,
            user => secrets::load(initial.engine, &initial.server, user),
        };
        // Someone who did not want an existing password stored should not have to say so again.
        let remember = initial.id == 0 || initial.user.is_empty() || stored.is_some();
        let password = stored.unwrap_or_default();
        let name = input("optional", initial.name.clone(), false);
        let server = input(server_hint(initial.engine), initial.server.clone(), false);
        let database = input(database_hint(initial.engine), initial.database.clone(), false);
        let user = input("user name", initial.user.clone(), false);
        let password = input("password", password, true);
        let mut subscriptions = vec![cx.subscribe(&server, |this: &mut Self, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.find_missing(CHECK_DELAY, cx);
            }
        })];
        // Typing hides the outcome of a test.
        subscriptions.extend([&database, &user, &password].map(|input| cx.observe(input, |_, _, cx| cx.notify())));
        let others = others.iter().filter(|c| c.id != initial.id && c.color != 0);
        let taken: Vec<_> = others.map(|c| (c.color, c.title().to_string())).collect();
        // A copy leaves the color to the original.
        let copied = initial.id == 0 && taken.iter().any(|(color, _)| *color == initial.color);
        let mut this = Self {
            engine: initial.engine,
            windows_auth: initial.user.is_empty(),
            encrypt: initial.encrypt,
            trust_cert: initial.trust_cert,
            remember,
            color: if copied { 0 } else { initial.color },
            taken,
            initial,
            name,
            error: None,
            missing: None,
            check: None,
            server,
            database,
            user,
            password,
            attempt: None,
            _subscriptions: subscriptions,
        };
        this.find_missing(Duration::ZERO, cx);
        this
    }

    pub fn set_engine(&mut self, engine: Engine, window: &mut Window, cx: &mut Context<Self>) {
        let previous = std::mem::replace(&mut self.engine, engine);
        if previous == engine {
            return;
        }
        self.error = None;
        self.missing = None;
        self.server.update(cx, |input, cx| {
            input.set_placeholder(server_hint(engine), window, cx);
            match engine {
                Engine::Postgres | Engine::MySql if input.value().is_empty() => {
                    input.set_value("localhost", window, cx)
                }
                // Not enough there: a service name is needed too.
                Engine::Oracle if input.value() == "localhost" => input.set_value("", window, cx),
                _ => {}
            }
        });
        self.database.update(cx, |input, cx| input.set_placeholder(database_hint(engine), window, cx));
        self.user.update(cx, |input, cx| {
            if input.value().is_empty() || input.value() == previous.default_user() {
                input.set_value(engine.default_user(), window, cx);
            }
        });
        self.find_missing(Duration::ZERO, cx);
    }

    fn uses_windows_auth(&self) -> bool {
        self.windows_auth && self.engine == Engine::SqlServer
    }

    /// Looks for missing software in the background. Replaces a check that is still running.
    fn find_missing(&mut self, delay: Duration, cx: &mut Context<Self>) {
        let (engine, server) = (self.engine, self.server.read(cx).value().to_string());
        self.check = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let missing = prerequisite::check(engine, server).await;
            let _ = this.update(cx, |this, cx| {
                this.missing = missing;
                this.check = None;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn render_missing(&self, missing: Missing, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let url = missing.url;
        v_flex()
            .p_3()
            .gap_2()
            .rounded(cx.theme().radius)
            .border_1()
            .border_color(cx.theme().warning)
            .text_sm()
            .child(missing.message)
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("download")
                            .small()
                            .icon(IconName::ExternalLink)
                            .label("Download page")
                            .tooltip(url)
                            .on_click(move |_, _, cx| cx.open_url(url)),
                    )
                    .child(
                        Button::new("check-again")
                            .small()
                            .ghost()
                            .label("Check again")
                            .loading(self.check.is_some())
                            .on_click(cx.listener(|this, _, _, cx| this.find_missing(Duration::ZERO, cx))),
                    ),
            )
    }

    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        self.server.update(cx, |input, cx| input.focus(window, cx));
    }

    fn options(&self, cx: &App) -> Result<ConnectOptions, &'static str> {
        let value = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let (server, database, user) = (value(&self.server), value(&self.database), value(&self.user));
        if server.is_empty() {
            return Err("Server is required.");
        }
        if !self.uses_windows_auth() && user.is_empty() {
            return Err("User name is required.");
        }
        let auth = if self.uses_windows_auth() {
            Auth::Windows
        } else {
            // Not trimmed: spaces are valid in passwords.
            Auth::Sql { user, password: self.password.read(cx).value().to_string() }
        };
        Ok(ConnectOptions {
            engine: self.engine,
            server,
            database,
            auth,
            encrypt: self.encrypt,
            trust_cert: self.trust_cert,
        })
    }

    /// Like `options`, but shows what is wrong with the form.
    fn checked_options(&mut self, cx: &mut Context<Self>) -> Option<ConnectOptions> {
        let options = self.options(cx);
        self.error = options.as_ref().err().map(|error| (*error).into());
        cx.notify();
        options.ok()
    }

    fn connection(&self, options: &ConnectOptions, cx: &App) -> SavedConnection {
        let name = self.name.read(cx).value().trim().to_string();
        let mut connection = SavedConnection {
            id: self.initial.id,
            name,
            engine: options.engine,
            server: options.server.clone(),
            database: options.database.clone(),
            user: options.user().to_string(),
            encrypt: options.encrypt,
            trust_cert: options.trust_cert,
            color: self.color,
        };
        // A new connection that started as a copy should not get the name and color of the original.
        if connection.id == 0 && !connection.same_target(&self.initial) {
            if connection.name == self.initial.name {
                connection.name.clear();
            }
            if connection.color == self.initial.color {
                connection.color = 0;
            }
        }
        connection
    }

    fn finish(&mut self, options: ConnectOptions, opened: Option<Opened>, cx: &mut Context<Self>) {
        let connection = self.connection(&options, cx);
        cx.emit(ConnectRequest { connection, options, remember: self.remember, opened: RefCell::new(opened) });
    }

    /// Keeps the form open with a reason.
    pub fn reject(&mut self, reason: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.attempt = None;
        self.error = Some(reason.into());
        cx.notify();
    }

    /// Saves without connecting.
    pub fn save(&mut self, cx: &mut Context<Self>) {
        self.attempt = None;
        if let Some(options) = self.checked_options(cx) {
            self.finish(options, None, cx);
        }
    }

    /// Tries the connection without saving it or its password.
    pub fn test_connection(&mut self, cx: &mut Context<Self>) {
        self.start(Purpose::Test, cx);
    }

    pub fn connect(&mut self, cx: &mut Context<Self>) {
        // Enter may be pressed again while it is still trying.
        if self.running(cx) != Some(Purpose::Connect) {
            self.start(Purpose::Connect, cx);
        }
    }

    /// Gives up a running attempt, so that a closed form cannot connect any more.
    pub fn stop(&mut self) {
        self.attempt = None;
    }

    /// Replaces an attempt that is still running.
    fn start(&mut self, purpose: Purpose, cx: &mut Context<Self>) {
        self.attempt = None;
        let Some(options) = self.checked_options(cx) else { return };
        let opening = db::open(options.clone());
        let task = cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let result = opening.await;
            let _ = this.update(cx, |this, cx| this.finish_attempt(result, started.elapsed(), cx));
        });
        self.attempt = Some(Attempt { purpose, options, outcome: None, _task: task });
    }

    fn finish_attempt(&mut self, result: Result<Opened, String>, elapsed: Duration, cx: &mut Context<Self>) {
        // An outcome for other settings than those shown would mislead, and must not connect.
        let current = self.current_attempt(cx).map(|a| (a.purpose, a.options.clone()));
        let Some((purpose, options)) = current else {
            self.attempt = None;
            return;
        };
        cx.notify();
        let outcome = match result {
            Ok(opened) if purpose == Purpose::Connect => {
                self.attempt = None;
                return self.finish(options, Some(opened), cx);
            }
            Ok(Opened { connected: Event::Connected { database, version, .. }, .. }) => {
                let mut text = format!("Connected to {} {version}", options.engine.label());
                if !database.is_empty() {
                    text += &format!(", database {database}");
                }
                Ok(format!("{text} ({} ms)", elapsed.as_millis()).into())
            }
            Ok(_) => Err("The connection was closed.".into()),
            Err(message) => Err(message.into()),
        };
        if let Some(attempt) = &mut self.attempt {
            attempt.outcome = Some(outcome);
        }
    }

    /// The attempt with what the form says now.
    fn current_attempt(&self, cx: &App) -> Option<&Attempt> {
        self.attempt.as_ref().filter(|attempt| self.options(cx).as_ref() == Ok(&attempt.options))
    }

    fn running(&self, cx: &App) -> Option<Purpose> {
        self.current_attempt(cx).filter(|attempt| attempt.outcome.is_none()).map(|attempt| attempt.purpose)
    }

    fn render_colors(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let offered = palette::offered_tags(|color| self.taken.iter().any(|(taken, _)| *taken == color));
        // Its own color stays in sight when others have become free.
        let offered = offered.max(self.color.into());
        let names = std::iter::once("No color").chain(palette::TAGS.iter().take(offered).map(|tag| tag.0));
        let swatches = names.enumerate().map(|(ix, name)| {
            let color = palette::tag(ix as u8, cx);
            let border = color.unwrap_or(cx.theme().muted_foreground);
            let selected = self.color == ix as u8;
            let user = self.taken.iter().find(|(color, _)| usize::from(*color) == ix).map(|(_, name)| name);
            let free = user.is_none();
            let ring = if selected { cx.theme().foreground } else { cx.theme().transparent };
            Button::new(("color", ix))
                .ghost()
                .small()
                .tooltip(user.map_or(name.to_string(), |user| format!("{name}, used by {user}")))
                .selected(selected)
                .when(!free && !selected, |button| button.opacity(0.25))
                .debug_selector(move || format!("color-{ix}"))
                .child(
                    div().p(px(2.)).rounded_full().border_2().border_color(ring).child(
                        div().size(px(14.)).rounded_full().border_1().border_color(border).when_some(color, |d, c| d.bg(c)),
                    ),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if free {
                        this.color = ix as u8;
                        cx.notify();
                    }
                }))
        });
        v_flex()
            .gap_1()
            .child(div().text_sm().text_color(cx.theme().muted_foreground).child("Color of its tabs"))
            .child(h_flex().flex_wrap().gap_1().children(swatches.collect::<Vec<_>>()))
    }

    fn render_actions(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let running = self.running(cx);
        let outcome = self.current_attempt(cx).and_then(|attempt| attempt.outcome.clone()).map(|outcome| {
            let (color, text) = match outcome {
                Ok(text) => (cx.theme().success, text),
                Err(text) => (cx.theme().danger, text),
            };
            div().text_sm().text_color(color).child(text)
        });
        v_flex().gap_3().children(outcome).child(
            h_flex()
                .gap_2()
                .child(
                    Button::new("test-connection")
                        .label("Test connection")
                        .loading(running == Some(Purpose::Test))
                        .on_click(cx.listener(|this, _, _, cx| this.test_connection(cx))),
                )
                .child(div().flex_1())
                .child(Button::new("cancel").label("Cancel").on_click(cx.listener(|this, _, window, cx| {
                    this.stop();
                    window.close_dialog(cx);
                })))
                .child(
                    Button::new("save")
                        .label("Save")
                        .tooltip("Save without connecting")
                        .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                )
                .child(
                    Button::new("connect")
                        .primary()
                        .label(if running == Some(Purpose::Connect) { "Connecting…" } else { "Connect" })
                        .loading(running == Some(Purpose::Connect))
                        .on_click(cx.listener(|this, _, _, cx| this.connect(cx))),
                ),
        )
    }
}

pub fn open_dialog(form: Entity<ConnectForm>, window: &mut Window, cx: &mut App) {
    let title = if form.read(cx).initial.id == 0 { "Connect" } else { "Edit connection" };
    window.open_dialog(cx, {
        let form = form.clone();
        move |dialog, _, _| {
            let (on_enter, on_cancel) = (form.clone(), form.clone());
            dialog
                .title(title)
                .w(px(480.))
                .child(form.clone())
                // The dialog closes once the connection works.
                .on_ok(move |_, _, cx| {
                    on_enter.update(cx, |form, cx| form.connect(cx));
                    false
                })
                .on_cancel(move |_, _, cx| {
                    on_cancel.update(cx, |form, _| form.stop());
                    true
                })
        }
    });
    // The dialog takes focus when it opens, so the field has to ask for it afterwards.
    window.defer(cx, move |window, cx| form.update(cx, |form, cx| form.focus(window, cx)));
}

fn server_hint(engine: Engine) -> &'static str {
    match engine {
        Engine::SqlServer => "server, server\\instance or server,port",
        Engine::Oracle => "server:port/service, or a name from tnsnames.ora",
        _ => "server or server:port",
    }
}

fn database_hint(engine: Engine) -> &'static str {
    match engine {
        Engine::Oracle => "your own schema",
        _ => "default database",
    }
}

impl Render for ConnectForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let field = |label: &'static str, input: Input| {
            v_flex().gap_1().child(div().text_sm().text_color(muted).child(label)).child(input)
        };
        v_flex()
            .gap_3()
            .child(
                TabBar::new("engine")
                    .segmented()
                    .selected_index(Engine::ALL.iter().position(|e| *e == self.engine).unwrap_or(0))
                    .children(Engine::ALL.map(|e| 
                        Tab::new().flex_1().child(
                            h_flex()
                                .gap_1p5()
                                .justify_center()
                                .child(engine_icon(e).small())
                                .child(e.label()),
                        )
                    ))
                    .on_click(cx.listener(|this, ix: &usize, window, cx| this.set_engine(Engine::ALL[*ix], window, cx))),
            )
            .child(field("Name", Input::new(&self.name)))
            .child(self.render_colors(cx))
            .child(field("Server", Input::new(&self.server)))
            .children(self.missing.clone().map(|missing| self.render_missing(missing, cx)))
            .child(field(if self.engine == Engine::Oracle { "Schema" } else { "Database" }, Input::new(&self.database)))
            .when(self.engine == Engine::SqlServer, |this| {
                this.child(
                    Checkbox::new("windows-auth")
                        .label("Windows Authentication")
                        .checked(self.windows_auth)
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            this.windows_auth = *on;
                            cx.notify();
                        })),
                )
            })
            .when(!self.uses_windows_auth(), |this| {
                this.child(field("User name", Input::new(&self.user)))
                    .child(field("Password", Input::new(&self.password).mask_toggle()))
                    .child(
                        Checkbox::new("remember")
                            .label("Remember password (Windows Credential Manager)")
                            .checked(self.remember)
                            .on_click(cx.listener(|this, on: &bool, _, cx| {
                                this.remember = *on;
                                cx.notify();
                            })),
                    )
            })
            .map(|this| {
                if self.engine == Engine::Oracle {
                    // The Oracle client decides this from the server name and its own configuration.
                    return this.child(div().text_sm().text_color(muted).child(
                        "The password is always sent encrypted. For everything else, use a tcps:// address or the \
                         settings in sqlnet.ora.",
                    ));
                }
                this.child(Checkbox::new("encrypt").label("Encrypt connection").checked(self.encrypt).on_click(
                    cx.listener(|this, on: &bool, _, cx| {
                        this.encrypt = *on;
                        cx.notify();
                    }),
                ))
                .child(
                    Checkbox::new("trust").label("Trust server certificate").checked(self.trust_cert).on_click(
                        cx.listener(|this, on: &bool, _, cx| {
                            this.trust_cert = *on;
                            cx.notify();
                        }),
                    ),
                )
            })
            .children(self.error.clone().map(|e| div().text_sm().text_color(cx.theme().danger).child(e)))
            .child(self.render_actions(cx))
    }
}

#[cfg(test)]
impl ConnectForm {
    pub fn missing(&self) -> Option<&Missing> {
        self.missing.as_ref().filter(|_| self.check.is_none())
    }

    pub fn set_server(&mut self, server: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.server.update(cx, |input, cx| input.set_value(server.to_string(), window, cx));
        self.find_missing(Duration::ZERO, cx);
    }

    /// `None` while a test runs, and when the form changed since the last one.
    pub fn test_outcome(&self, cx: &App) -> Option<Result<SharedString, SharedString>> {
        self.current_attempt(cx)?.outcome.clone()
    }

    pub fn set_name(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.name.update(cx, |input, cx| input.set_value(name.to_string(), window, cx));
    }

    pub fn is_connecting(&self, cx: &App) -> bool {
        self.running(cx) == Some(Purpose::Connect)
    }

    pub fn set_database(&mut self, database: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.database.update(cx, |input, cx| input.set_value(database.to_string(), window, cx));
    }

    pub fn values(&self, cx: &App) -> (Engine, String, String) {
        (self.engine, self.server.read(cx).value().to_string(), self.user.read(cx).value().to_string())
    }
}
