use std::collections::HashMap;
use std::future::Future;

use gpui::{
    deferred, div, prelude::*, px, rgb, size, App, Application, Bounds, Context, Div, ElementId,
    FocusHandle, FontWeight, KeyDownEvent, MouseButton, Rgba, ScrollHandle, SharedString, Stateful,
    TitlebarOptions, Window, WindowAppearance, WindowBounds, WindowOptions,
};

use crate::k8s::config::{self, Config, InnerConfig, Kind};
use crate::k8s::{Forward, K8s};

#[derive(Clone, Copy)]
struct Theme {
    /// The window, and the inside of inputs.
    background: Rgba,
    /// Panels and cards that sit on the background.
    surface: Rgba,
    border: Rgba,
    hover: Rgba,
    text: Rgba,
    muted: Rgba,
    accent: Rgba,
    accent_hover: Rgba,
    on_accent: Rgba,
    danger: Rgba,
    success: Rgba,
}

impl Theme {
    /// Follows the system's light or dark appearance.
    fn of(window: &Window) -> Self {
        match window.appearance() {
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self {
                background: rgb(0xf5f6f8),
                surface: rgb(0xffffff),
                border: rgb(0xdfe3e8),
                hover: rgb(0xedf0f4),
                text: rgb(0x1c2024),
                muted: rgb(0x6b7280),
                accent: rgb(0x2563eb),
                accent_hover: rgb(0x1d4ed8),
                on_accent: rgb(0xffffff),
                danger: rgb(0xd92d20),
                success: rgb(0x16a34a),
            },
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self {
                background: rgb(0x15171c),
                surface: rgb(0x1e2128),
                border: rgb(0x333843),
                hover: rgb(0x2a2e38),
                text: rgb(0xe6e8eb),
                muted: rgb(0x9aa1ad),
                accent: rgb(0x3b82f6),
                accent_hover: rgb(0x60a5fa),
                on_accent: rgb(0xffffff),
                danger: rgb(0xf87171),
                success: rgb(0x4ade80),
            },
        }
    }
}

enum State {
    Starting,
    Listening,
    /// Why the forward could not be started.
    Failed(SharedString),
}

struct Row {
    /// Stable across removals, unlike the position in `rows`.
    id: usize,
    config: Config,
    state: State,
    /// Dropping the row stops the forward.
    _forward: Forward,
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Context,
    Namespace,
    /// The pod or the service.
    Target,
}

enum Status {
    None,
    /// Holds the dropdown whose options are being fetched.
    Loading(Field),
    Error(SharedString),
}

struct AddForm {
    contexts: Vec<String>,
    namespaces: Vec<String>,
    /// Whether `targets` and `target` are pods or services.
    kind: Kind,
    targets: Vec<String>,
    /// The first TCP port each pod or service declares, if any.
    target_ports: HashMap<String, u16>,
    context: Option<String>,
    namespace: Option<String>,
    target: Option<String>,
    /// The dropdown whose options are showing.
    open: Option<Field>,
    /// What was typed into the open dropdown. Its options are filtered by it.
    query: String,
    /// Position, among the filtered options, of the one Enter would pick.
    highlight: usize,
    /// One per dropdown, indexed by `Field`.
    dropdown_focus: [FocusHandle; 3],
    options_scroll: ScrollHandle,
    remote_port: String,
    local_port: String,
    remote_port_focus: FocusHandle,
    local_port_focus: FocusHandle,
    status: Status,
}

impl AddForm {
    fn plural(&self, field: Field) -> &'static str {
        match (field, self.kind) {
            (Field::Context, _) => "contexts",
            (Field::Namespace, _) => "namespaces",
            (Field::Target, Kind::Pod) => "pods",
            (Field::Target, Kind::Service) => "services",
        }
    }

    fn options(&self, field: Field) -> &[String] {
        match field {
            Field::Context => &self.contexts,
            Field::Namespace => &self.namespaces,
            Field::Target => &self.targets,
        }
    }

    /// Shows the dropdown's options, starting from an empty query.
    fn open(&mut self, field: Field) {
        if self.open != Some(field) {
            self.open = Some(field);
            self.query.clear();
            self.highlight = 0;
        }
    }
}

struct ForwardsView {
    /// `None` when the config or the kubeconfig could not be loaded, see `error`.
    k8s: Option<K8s>,
    rows: Vec<Row>,
    next_row_id: usize,
    form: Option<AddForm>,
    /// A startup failure, or the last action that failed.
    error: Option<SharedString>,
}

impl ForwardsView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            k8s: None,
            rows: vec![],
            next_row_id: 0,
            form: None,
            error: None,
        };

        let loaded =
            config::load().and_then(|file| Ok((K8s::new(file.kubeconfig.as_deref())?, file)));
        match loaded {
            Ok((k8s, file)) => {
                this.k8s = Some(k8s);
                for forward in file.forwards {
                    this.start(forward.into(), cx);
                }
            }
            Err(e) => {
                tracing::error!("Failed to start: {e:#}");
                this.error = Some(describe(&e));
            }
        }

        // Repaint when the system switches between light and dark.
        cx.observe_window_appearance(window, |_, _, cx| cx.notify())
            .detach();

        // Runs on every platform, unlike code placed after `Application::run`, which macOS never reaches.
        cx.on_app_quit(|this, _| {
            // Stop the forwards, then the runtime they ran on.
            this.rows.clear();
            this.k8s = None;
            async {}
        })
        .detach();

        this
    }

    /// Lists the forward and starts it, recording the error on its row if that fails.
    fn start(&mut self, config: Config, cx: &mut Context<Self>) {
        let Some(k8s) = &self.k8s else { return };
        let (forward, started) = k8s.forward(config.clone());
        let id = self.next_row_id;
        self.next_row_id += 1;
        self.rows.push(Row {
            id,
            config,
            state: State::Starting,
            _forward: forward,
        });

        cx.spawn(async move |this, cx| {
            let state = match started.await {
                Ok(()) => State::Listening,
                Err(e) => {
                    tracing::error!("Failed to start forward: {e:#}");
                    State::Failed(describe(&e))
                }
            };
            this.update(cx, |this, cx| {
                // The row may have been removed in the meantime.
                if let Some(row) = this.rows.iter_mut().find(|row| row.id == id) {
                    row.state = state;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Deletes the forward from the config file, then stops and unlists it.
    fn remove(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(idx) = self.rows.iter().position(|row| row.id == id) else {
            return;
        };
        self.error = None;
        match config::remove_forward(&self.rows[idx].config.0) {
            Ok(()) => {
                self.rows.remove(idx);
            }
            Err(e) => {
                tracing::error!("Failed to remove forward: {e:#}");
                self.error = Some(describe(&e));
            }
        }
        cx.notify();
    }

    fn open_form(&mut self, cx: &mut Context<Self>) {
        let Some(k8s) = &self.k8s else { return };
        let contexts = k8s.contexts();
        // Start from the context kubectl would use.
        let preselected = k8s.current_context().or_else(|| only(&contexts));
        self.error = None;
        self.form = Some(AddForm {
            contexts,
            namespaces: vec![],
            kind: Kind::Pod,
            targets: vec![],
            target_ports: HashMap::new(),
            context: None,
            namespace: None,
            target: None,
            open: None,
            query: String::new(),
            highlight: 0,
            dropdown_focus: [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()],
            options_scroll: ScrollHandle::new(),
            remote_port: String::new(),
            local_port: String::new(),
            remote_port_focus: cx.focus_handle(),
            local_port_focus: cx.focus_handle(),
            status: Status::None,
        });
        if let Some(context) = preselected {
            self.select(Field::Context, context, cx);
        }
        cx.notify();
    }

    fn select(&mut self, field: Field, value: String, cx: &mut Context<Self>) {
        let (Some(form), Some(k8s)) = (&mut self.form, &self.k8s) else {
            return;
        };
        form.open = None;
        form.status = Status::None;
        form.target = None;

        match field {
            Field::Context => {
                form.namespace = None;
                form.namespaces.clear();
                form.targets.clear();
                form.context = Some(value.clone());
                let task = k8s.namespaces(value);
                self.load(Field::Namespace, task, Self::set_namespaces, cx);
            }
            Field::Namespace => {
                form.namespace = Some(value);
                self.load_targets(cx);
            }
            Field::Target => {
                if let Some(port) = form.target_ports.get(&value) {
                    form.remote_port = port.to_string();
                    // Suggest the same local port, unless one was typed or it is taken.
                    let taken = self.rows.iter().any(|row| row.config.0.local_port == *port);
                    if form.local_port.is_empty() && !taken {
                        form.local_port = port.to_string();
                    }
                }
                form.target = Some(value);
            }
        }
        cx.notify();
    }

    /// Switches the form between forwarding to a pod and to a service.
    fn set_kind(&mut self, kind: Kind, cx: &mut Context<Self>) {
        let Some(form) = self.form.as_mut().filter(|form| form.kind != kind) else {
            return;
        };
        form.kind = kind;
        form.open = None;
        form.target = None;
        self.load_targets(cx);
        cx.notify();
    }

    /// Lists the selected namespace's pods or services, whichever the form is set to.
    fn load_targets(&mut self, cx: &mut Context<Self>) {
        let (Some(form), Some(k8s)) = (&mut self.form, &self.k8s) else {
            return;
        };
        form.targets.clear();
        form.target_ports.clear();
        let (Some(context), Some(namespace)) = (form.context.clone(), form.namespace.clone())
        else {
            return;
        };
        let task = k8s.targets(context, namespace, form.kind);
        self.load(Field::Target, task, Self::set_targets, cx);
    }

    /// Typing into a dropdown filters its options; the arrows and Enter pick one.
    // shortcut: text can only be added and deleted at the end, with no cursor, selection
    // or IME; swap in a real text input (gpui's `EntityInputHandler`) if that is needed.
    fn key_in_dropdown(&mut self, field: Field, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        let keystroke = &event.keystroke;
        let is_open = form.open == Some(field);
        let command = keystroke.modifiers.control || keystroke.modifiers.platform;

        match keystroke.key.as_str() {
            "escape" => form.open = None,
            "enter" if !is_open => return self.submit(cx),
            "enter" => {
                let matches = matching(form.options(field), &form.query);
                let choice = match matches.get(form.highlight) {
                    Some(option) => Some((*option).clone()),
                    // A name the cluster did not list, e.g. when listing is not permitted.
                    // A context has to come from the kubeconfig, so it cannot be made up.
                    None => (field != Field::Context && !form.query.is_empty())
                        .then(|| form.query.clone()),
                };
                if let Some(value) = choice {
                    return self.select(field, value, cx);
                }
            }
            // The first press only opens the list.
            "down" | "up" if !is_open => form.open(field),
            "down" | "up" => {
                let last = matching(form.options(field), &form.query)
                    .len()
                    .saturating_sub(1);
                form.highlight = match keystroke.key.as_str() {
                    "down" => (form.highlight + 1).min(last),
                    _ => form.highlight.saturating_sub(1),
                };
                form.options_scroll.scroll_to_item(form.highlight);
            }
            "backspace" => {
                form.open(field);
                form.query.pop();
                form.highlight = 0;
            }
            key => {
                let typed = match key {
                    "v" if keystroke.modifiers.secondary() => {
                        cx.read_from_clipboard().and_then(|item| item.text())
                    }
                    _ if command => None,
                    _ => keystroke.key_char.clone(),
                };
                // Names are a single line, so only the first line of a paste is taken.
                let typed = typed.unwrap_or_default();
                let typed = typed.trim_start().lines().next().unwrap_or_default();
                if typed.is_empty() || typed.chars().any(char::is_control) {
                    return;
                }
                form.open(field);
                form.query.push_str(typed);
                form.highlight = 0;
            }
        }
        cx.notify();
    }

    /// Fetches a dropdown's options from the cluster and hands them to `store`.
    fn load<T: 'static>(
        &mut self,
        what: Field,
        task: impl Future<Output = anyhow::Result<T>> + 'static,
        store: fn(&mut Self, T, &mut Context<Self>),
        cx: &mut Context<Self>,
    ) {
        let Some(form) = &mut self.form else { return };
        form.status = Status::Loading(what);
        let selection = (form.context.clone(), form.namespace.clone(), form.kind);

        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                // Drop the answer if the form was closed or the selection changed meanwhile.
                let Some(form) = this.form.as_mut().filter(|form| {
                    (form.context.clone(), form.namespace.clone(), form.kind) == selection
                }) else {
                    return;
                };
                match result {
                    Ok(loaded) => {
                        form.status = Status::None;
                        store(this, loaded, cx);
                    }
                    Err(e) => {
                        let what = form.plural(what);
                        tracing::error!("Failed to list {what}: {e:#}");
                        form.status =
                            Status::Error(describe(&e.context(format!("Failed to list {what}"))));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn set_namespaces(&mut self, mut namespaces: Vec<String>, cx: &mut Context<Self>) {
        let (Some(form), Some(k8s)) = (&mut self.form, &self.k8s) else {
            return;
        };
        namespaces.sort();
        // Start from the namespace kubectl would use, if the cluster has it.
        let preselected = form
            .context
            .as_deref()
            .map(|context| k8s.default_namespace(context))
            .filter(|namespace| namespaces.contains(namespace))
            .or_else(|| only(&namespaces));
        form.namespaces = namespaces;
        if let Some(namespace) = preselected {
            self.select(Field::Namespace, namespace, cx);
        }
    }

    fn set_targets(&mut self, mut targets: Vec<(String, Option<u16>)>, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        targets.sort();
        form.target_ports = targets
            .iter()
            .filter_map(|(name, port)| Some((name.clone(), (*port)?)))
            .collect();
        form.targets = targets.into_iter().map(|(name, _)| name).collect();
        if let Some(target) = only(&form.targets) {
            self.select(Field::Target, target, cx);
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let Some(form) = &self.form else { return };
        match self.save_new_forward(form) {
            Ok(config) => {
                self.form = None;
                self.start(config.into(), cx);
            }
            Err(e) => {
                if let Some(form) = &mut self.form {
                    form.status = Status::Error(describe(&e));
                }
            }
        }
        cx.notify();
    }

    /// Validates the form and appends the new forward to the config file.
    fn save_new_forward(&self, form: &AddForm) -> anyhow::Result<InnerConfig> {
        let (Some(context), Some(namespace), Some(target)) = (
            form.context.clone(),
            form.namespace.clone(),
            form.target.clone(),
        ) else {
            anyhow::bail!("Select a context, a namespace and a pod or service");
        };
        let port = |text: &str| text.parse::<u16>().ok().filter(|port| *port != 0);
        let (Some(remote_port), Some(local_port)) =
            (port(&form.remote_port), port(&form.local_port))
        else {
            anyhow::bail!("Both ports must be between 1 and 65535");
        };
        let taken = |row: &Row| row.config.0.local_port == local_port;
        if self.rows.iter().any(taken) {
            anyhow::bail!("Local port {local_port} is already forwarded");
        }

        let config = InnerConfig {
            context,
            kind: form.kind,
            name: target,
            namespace,
            remote_port,
            local_port,
        };
        config::add_forward(&config)?;
        Ok(config)
    }

    fn render_form(
        &self,
        form: &AddForm,
        theme: Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Div {
        let status = match &form.status {
            Status::None => div(),
            Status::Loading(what) => div()
                .text_color(theme.muted)
                .child(format!("Loading {}…", form.plural(*what))),
            Status::Error(e) => div().text_color(theme.danger).child(e.clone()),
        };
        // The current choice is filled in.
        let kind_button = |kind: Kind, label: &'static str| {
            let variant = if form.kind == kind {
                Variant::Primary
            } else {
                Variant::Secondary
            };
            button(label, label, variant, theme)
                .on_click(cx.listener(move |this, _, _, cx| this.set_kind(kind, cx)))
        };
        let ready = form.context.is_some()
            && form.namespace.is_some()
            && form.target.is_some()
            && !form.remote_port.is_empty()
            && !form.local_port.is_empty();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .bg(theme.surface)
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(dropdown(
                        Field::Context,
                        "Context",
                        &form.context,
                        form,
                        theme,
                        window,
                        cx,
                    ))
                    .child(dropdown(
                        Field::Namespace,
                        "Namespace",
                        &form.namespace,
                        form,
                        theme,
                        window,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(
                        labeled(
                            "Forward to",
                            theme,
                            div()
                                .flex()
                                .gap_1()
                                .child(kind_button(Kind::Pod, "Pod"))
                                .child(kind_button(Kind::Service, "Service")),
                        )
                        .flex_none(),
                    )
                    .child(dropdown(
                        Field::Target,
                        match form.kind {
                            Kind::Pod => "Pod",
                            Kind::Service => "Service",
                        },
                        &form.target,
                        form,
                        theme,
                        window,
                        cx,
                    ))
                    .child(port_field(
                        "Remote port",
                        &form.remote_port,
                        &form.remote_port_focus,
                        |form| &mut form.remote_port,
                        theme,
                        window,
                        cx,
                    ))
                    .child(port_field(
                        "Local port",
                        &form.local_port,
                        &form.local_port_focus,
                        |form| &mut form.local_port,
                        theme,
                        window,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(status.flex_1().min_w_0().text_xs())
                    .child(
                        button("cancel", "Cancel", Variant::Secondary, theme).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.form = None;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        button("submit", "Add forward", Variant::Primary, theme)
                            .when(!ready, |el| el.opacity(0.5))
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    ),
            )
    }

    fn render_row(&self, row: &Row, theme: Theme, cx: &Context<Self>) -> Div {
        let id = row.id;
        let config = &row.config.0;
        let (dot, error) = match &row.state {
            State::Starting => (theme.muted, None),
            State::Listening => (theme.success, None),
            State::Failed(e) => (theme.danger, Some(e.clone())),
        };

        div()
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .py_2()
            .bg(theme.surface)
            .border_1()
            .border_color(theme.border)
            .rounded_lg()
            .child(div().flex_none().size_2().rounded_full().bg(dot))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_none()
                                    .px_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(theme.border)
                                    .text_xs()
                                    .text_color(theme.muted)
                                    .child(match config.kind {
                                        Kind::Pod => "pod",
                                        Kind::Service => "service",
                                    }),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(row.config.podspec()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted)
                            .truncate()
                            .child(config.context.clone()),
                    )
                    .children(error.map(|e| div().text_xs().text_color(theme.danger).child(e))),
            )
            .child(div().flex_none().child(format!(
                "localhost:{} → {}",
                config.local_port, config.remote_port
            )))
            .child(
                button(("remove", id), "Remove", Variant::Danger, theme)
                    .on_click(cx.listener(move |this, _, _, cx| this.remove(id, cx))),
            )
    }
}

impl Render for ForwardsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::of(window);
        let summary = match self.rows.len() {
            0 => "Nothing is being forwarded".to_owned(),
            1 => "1 forward".to_owned(),
            n => format!("{n} forwards"),
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(theme.background)
            .text_color(theme.text)
            .text_sm()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .py_3()
                    .bg(theme.surface)
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Port forwards"),
                            )
                            .child(div().text_xs().text_color(theme.muted).child(summary)),
                    )
                    .when(self.form.is_none() && self.k8s.is_some(), |el| {
                        el.child(
                            button("add", "Add forward", Variant::Primary, theme)
                                .on_click(cx.listener(|this, _, _, cx| this.open_form(cx))),
                        )
                    }),
            )
            .children(
                self.form
                    .as_ref()
                    .map(|form| self.render_form(form, theme, window, cx)),
            )
            .children(self.error.clone().map(|e| {
                div()
                    .mx_4()
                    .mt_4()
                    .px_3()
                    .py_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.danger)
                    .text_color(theme.danger)
                    .child(e)
            }))
            .child(
                div()
                    .id("forwards")
                    .flex_1()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_4()
                    .when(self.rows.is_empty() && self.k8s.is_some(), |el| {
                        el.child(
                            div()
                                .py_8()
                                .flex()
                                .justify_center()
                                .text_color(theme.muted)
                                .child("Add a forward to reach a pod or a service on localhost."),
                        )
                    })
                    .children(self.rows.iter().map(|row| self.render_row(row, theme, cx))),
            )
    }
}

/// The only option, when there is exactly one to choose from.
fn only(options: &[String]) -> Option<String> {
    match options {
        [option] => Some(option.clone()),
        _ => None,
    }
}

/// The error with its causes. kube errors repeat their cause in their own message, so causes
/// that are already part of the text are skipped.
fn describe(e: &anyhow::Error) -> SharedString {
    let mut text = String::new();
    for cause in e.chain().map(|cause| cause.to_string()) {
        if !text.contains(&cause) {
            if !text.is_empty() {
                text += ": ";
            }
            text += &cause;
        }
    }
    text.into()
}

enum Variant {
    Primary,
    Secondary,
    Danger,
}

fn button(
    id: impl Into<ElementId>,
    label: &'static str,
    variant: Variant,
    theme: Theme,
) -> Stateful<Div> {
    let (background, hover, border, text) = match variant {
        Variant::Primary => (
            theme.accent,
            theme.accent_hover,
            theme.accent,
            theme.on_accent,
        ),
        Variant::Secondary => (theme.surface, theme.hover, theme.border, theme.text),
        Variant::Danger => (theme.surface, theme.hover, theme.border, theme.danger),
    };
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .h_8()
        .px_3()
        .rounded_md()
        .border_1()
        .border_color(border)
        .bg(background)
        .text_color(text)
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(label)
}

/// A control with its label above it.
fn labeled(label: &'static str, theme: Theme, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(div().text_xs().text_color(theme.muted).child(label))
        .child(control)
}

/// The options containing `query`, ignoring case.
fn matching<'a>(options: &'a [String], query: &str) -> Vec<&'a String> {
    let query = query.to_lowercase();
    let matches = |option: &&String| option.to_lowercase().contains(&query);
    options.iter().filter(matches).collect()
}

/// A dropdown that is also a text field: typing filters the options.
fn dropdown(
    field: Field,
    label: &'static str,
    selected: &Option<String>,
    form: &AddForm,
    theme: Theme,
    window: &Window,
    cx: &Context<ForwardsView>,
) -> Div {
    let open = form.open == Some(field);
    let focus = &form.dropdown_focus[field as usize];
    let options = form.options(field);
    // The query belongs to whichever dropdown is open.
    let query = if open { form.query.as_str() } else { "" };
    let matches = matching(options, query);
    let typing = open && focus.is_focused(window);

    let hint = match (field, &form.status) {
        _ if open => "Type to filter",
        (_, Status::Loading(loading)) if *loading == field => "Loading…",
        (Field::Namespace, _) if form.context.is_none() => "Select a context first",
        (Field::Target, _) if form.namespace.is_none() => "Select a namespace first",
        (Field::Context, _) if options.is_empty() => "No contexts in the kubeconfig",
        _ if options.is_empty() => "Type a name",
        _ => "Select or type…",
    };
    let text = if !query.is_empty() {
        div().child(query.to_owned())
    } else {
        match selected {
            // While open, the current choice is only a reminder of what would be replaced.
            Some(selected) if !open => div().child(selected.clone()),
            Some(selected) => div().text_color(theme.muted).child(selected.clone()),
            None => div().text_color(theme.muted).child(hint),
        }
    };
    let caret = || div().flex_none().w(px(1.)).h_4().bg(theme.accent);

    let input = div()
        .id(("dropdown", field as usize))
        .track_focus(focus)
        .flex()
        .items_center()
        .h_8()
        .px_2()
        .rounded_md()
        .border_1()
        .border_color(if open { theme.accent } else { theme.border })
        .bg(theme.background)
        .cursor_text()
        .hover(move |style| style.border_color(theme.accent))
        .focus(move |style| style.border_color(theme.accent))
        // With a query the caret follows the text; without one it leads the hint.
        .when(typing && query.is_empty(), |el| el.child(caret()))
        .child(text.min_w_0().truncate())
        .when(typing && !query.is_empty(), |el| el.child(caret()))
        .child(div().flex_1())
        // The spacing sits on the arrow alone, so the caret stays flush with the text.
        .child(div().flex_none().ml_1().text_color(theme.muted).child("▾"))
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(form) = &mut this.form {
                form.open(field);
                cx.notify();
            }
        }))
        // A click anywhere else closes the list. A click on an option also lands here, and
        // is handled by the option itself.
        .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
            if let Some(form) = this.form.as_mut().filter(|form| form.open == Some(field)) {
                form.open = None;
                cx.notify();
            }
        }))
        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
            this.key_in_dropdown(field, event, cx)
        }));

    let empty = match (options.is_empty(), query.is_empty(), field) {
        (true, true, _) => "Nothing to select".to_owned(),
        (_, false, Field::Namespace | Field::Target) => {
            format!("No match. Press Enter to use “{query}”.")
        }
        _ => "No match".to_owned(),
    };

    // Drawn after everything else, so the list floats over whatever is below the dropdown.
    let list = deferred(
        div()
            .id(("options", field as usize))
            .track_scroll(&form.options_scroll)
            .absolute()
            .top_full()
            .left_0()
            .right_0()
            .mt_1()
            .max_h(px(220.))
            .overflow_y_scroll()
            // Keeps clicks and hover away from what the list covers.
            .occlude()
            .py_1()
            .bg(theme.surface)
            .border_1()
            .border_color(theme.border)
            .rounded_md()
            .shadow_lg()
            .when(matches.is_empty(), |el| {
                el.child(div().px_2().py_1().text_color(theme.muted).child(empty))
            })
            .children(matches.iter().enumerate().map(|(idx, option)| {
                let value = (*option).clone();
                div()
                    .id(idx)
                    .px_2()
                    .py_1()
                    .truncate()
                    .cursor_pointer()
                    .when(selected.as_ref() == Some(*option), |el| {
                        el.text_color(theme.accent)
                    })
                    .when(idx == form.highlight, |el| el.bg(theme.hover))
                    .hover(move |style| style.bg(theme.hover))
                    .child((*option).clone())
                    // On press rather than on click: the press also closes the list.
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| this.select(field, value.clone(), cx)),
                    )
            })),
    );

    labeled(
        label,
        theme,
        div()
            .relative()
            .child(input)
            .when(open, |el| el.child(list)),
    )
    .flex_1()
    .min_w_0()
}

fn port_field(
    label: &'static str,
    value: &str,
    focus: &FocusHandle,
    text: fn(&mut AddForm) -> &mut String,
    theme: Theme,
    window: &Window,
    cx: &Context<ForwardsView>,
) -> Div {
    let input = div()
        .id(label)
        .track_focus(focus)
        .flex()
        .items_center()
        .h_8()
        .w_24()
        .px_2()
        .rounded_md()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .cursor_text()
        .focus(move |style| style.border_color(theme.accent))
        .child(value.to_owned())
        // A caret, so it is visible which field the keys go to.
        .when(focus.is_focused(window), |el| {
            el.child(div().w(px(1.)).h_4().bg(theme.accent))
        })
        // shortcut: digits, backspace and enter only, no selection or paste;
        // swap in a real text input if a free-text field is ever needed.
        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
            let Some(form) = &mut this.form else { return };
            let text = text(form);
            match event.keystroke.key.as_str() {
                "backspace" => {
                    text.pop();
                }
                "enter" => return this.submit(cx),
                key if text.len() < 5 && matches!(key.as_bytes(), [b'0'..=b'9']) => {
                    text.push_str(key)
                }
                _ => return,
            }
            cx.notify();
        }));

    labeled(label, theme, input).flex_none()
}

pub fn run() {
    Application::new().run(|cx: &mut App| {
        cx.on_window_closed(|cx| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();

        let bounds = Bounds::centered(None, size(px(782.), px(531.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(560.), px(360.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("K8S PF".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |window, cx| cx.new(|cx| ForwardsView::new(window, cx)),
        )
        .expect("Failed to open window");
        cx.activate(true);
    });
}
