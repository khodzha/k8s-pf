use std::collections::HashMap;
use std::future::Future;

use gpui::{
    deferred, div, prelude::*, px, rgb, size, App, Application, Bounds, Context, Div, ElementId,
    FocusHandle, FontWeight, KeyDownEvent, Rgba, SharedString, Stateful, TitlebarOptions, Window,
    WindowAppearance, WindowBounds, WindowOptions,
};

use crate::k8s::config::{self, Config, InnerConfig};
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
    Pod,
}

impl Field {
    fn plural(self) -> &'static str {
        match self {
            Field::Context => "contexts",
            Field::Namespace => "namespaces",
            Field::Pod => "pods",
        }
    }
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
    pods: Vec<String>,
    /// The first TCP port each pod declares, if any.
    pod_ports: HashMap<String, u16>,
    context: Option<String>,
    namespace: Option<String>,
    pod: Option<String>,
    /// The dropdown whose options are showing.
    open: Option<Field>,
    pod_port: String,
    local_port: String,
    pod_port_focus: FocusHandle,
    local_port_focus: FocusHandle,
    status: Status,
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
            pods: vec![],
            pod_ports: HashMap::new(),
            context: None,
            namespace: None,
            pod: None,
            open: None,
            pod_port: String::new(),
            local_port: String::new(),
            pod_port_focus: cx.focus_handle(),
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
        form.pod = None;

        match field {
            Field::Context => {
                form.namespace = None;
                form.namespaces.clear();
                form.pods.clear();
                form.context = Some(value.clone());
                let task = k8s.namespaces(value);
                self.load(Field::Namespace, task, Self::set_namespaces, cx);
            }
            Field::Namespace => {
                let Some(context) = form.context.clone() else {
                    return;
                };
                form.pods.clear();
                form.namespace = Some(value.clone());
                let task = k8s.pods(context, value);
                self.load(Field::Pod, task, Self::set_pods, cx);
            }
            Field::Pod => {
                if let Some(port) = form.pod_ports.get(&value) {
                    form.pod_port = port.to_string();
                    // Suggest the same local port, unless one was typed or it is taken.
                    let taken = self.rows.iter().any(|row| row.config.0.local_port == *port);
                    if form.local_port.is_empty() && !taken {
                        form.local_port = port.to_string();
                    }
                }
                form.pod = Some(value);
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
        let selection = (form.context.clone(), form.namespace.clone());

        cx.spawn(async move |this, cx| {
            let result = task.await;
            this.update(cx, |this, cx| {
                // Drop the answer if the form was closed or the selection changed meanwhile.
                let Some(form) = this
                    .form
                    .as_mut()
                    .filter(|form| (form.context.clone(), form.namespace.clone()) == selection)
                else {
                    return;
                };
                match result {
                    Ok(loaded) => {
                        form.status = Status::None;
                        store(this, loaded, cx);
                    }
                    Err(e) => {
                        let what = what.plural();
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

    fn set_pods(&mut self, mut pods: Vec<(String, Option<u16>)>, cx: &mut Context<Self>) {
        let Some(form) = &mut self.form else { return };
        pods.sort();
        form.pod_ports = pods
            .iter()
            .filter_map(|(name, port)| Some((name.clone(), (*port)?)))
            .collect();
        form.pods = pods.into_iter().map(|(name, _)| name).collect();
        if let Some(pod) = only(&form.pods) {
            self.select(Field::Pod, pod, cx);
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
        let (Some(context), Some(namespace), Some(pod)) = (
            form.context.clone(),
            form.namespace.clone(),
            form.pod.clone(),
        ) else {
            anyhow::bail!("Select a context, a namespace and a pod");
        };
        let port = |text: &str| text.parse::<u16>().ok().filter(|port| *port != 0);
        let (Some(pod_port), Some(local_port)) = (port(&form.pod_port), port(&form.local_port))
        else {
            anyhow::bail!("Both ports must be between 1 and 65535");
        };
        let taken = |row: &Row| row.config.0.local_port == local_port;
        if self.rows.iter().any(taken) {
            anyhow::bail!("Local port {local_port} is already forwarded");
        }

        let config = InnerConfig {
            context,
            pod,
            namespace,
            pod_port,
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
                .child(format!("Loading {}…", what.plural())),
            Status::Error(e) => div().text_color(theme.danger).child(e.clone()),
        };
        let ready = form.context.is_some()
            && form.namespace.is_some()
            && form.pod.is_some()
            && !form.pod_port.is_empty()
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
                        &form.contexts,
                        form,
                        theme,
                        cx,
                    ))
                    .child(dropdown(
                        Field::Namespace,
                        "Namespace",
                        &form.namespace,
                        &form.namespaces,
                        form,
                        theme,
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .child(dropdown(
                        Field::Pod,
                        "Pod",
                        &form.pod,
                        &form.pods,
                        form,
                        theme,
                        cx,
                    ))
                    .child(port_field(
                        "Pod port",
                        &form.pod_port,
                        &form.pod_port_focus,
                        |form| &mut form.pod_port,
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
                    .child(button("cancel", "Cancel", Kind::Secondary, theme).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.form = None;
                            cx.notify();
                        }),
                    ))
                    .child(
                        button("submit", "Add forward", Kind::Primary, theme)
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
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(row.config.podspec()),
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
                config.local_port, config.pod_port
            )))
            .child(
                button(("remove", id), "Remove", Kind::Danger, theme)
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
                            button("add", "Add forward", Kind::Primary, theme)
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
                                .child("Add a forward to reach a pod's port on localhost."),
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

enum Kind {
    Primary,
    Secondary,
    Danger,
}

fn button(
    id: impl Into<ElementId>,
    label: &'static str,
    kind: Kind,
    theme: Theme,
) -> Stateful<Div> {
    let (background, hover, border, text) = match kind {
        Kind::Primary => (
            theme.accent,
            theme.accent_hover,
            theme.accent,
            theme.on_accent,
        ),
        Kind::Secondary => (theme.surface, theme.hover, theme.border, theme.text),
        Kind::Danger => (theme.surface, theme.hover, theme.border, theme.danger),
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

fn dropdown(
    field: Field,
    label: &'static str,
    selected: &Option<String>,
    options: &[String],
    form: &AddForm,
    theme: Theme,
    cx: &Context<ForwardsView>,
) -> Div {
    let open = form.open == Some(field);
    let placeholder = match form.status {
        Status::Loading(loading) if loading == field => "Loading…",
        _ if options.is_empty() => "—",
        _ => "Select…",
    };
    let value = match selected {
        Some(selected) => div().child(selected.clone()),
        None => div().text_color(theme.muted).child(placeholder),
    };

    let button = div()
        .id(("dropdown", field as usize))
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .h_8()
        .px_2()
        .rounded_md()
        .border_1()
        .border_color(if open { theme.accent } else { theme.border })
        .bg(theme.background)
        .cursor_pointer()
        .hover(move |style| style.border_color(theme.accent))
        .child(value.flex_1().min_w_0().truncate())
        .child(div().flex_none().text_color(theme.muted).child("▾"))
        .on_click(cx.listener(move |this, _, _, cx| {
            if let Some(form) = &mut this.form {
                form.open = (form.open != Some(field)).then_some(field);
                cx.notify();
            }
        }));

    // Drawn after everything else, so the list floats over whatever is below the dropdown.
    let list = deferred(
        div()
            .id(("options", field as usize))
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
            .when(options.is_empty(), |el| {
                el.child(
                    div()
                        .px_2()
                        .py_1()
                        .text_color(theme.muted)
                        .child("Nothing to select"),
                )
            })
            .children(options.iter().enumerate().map(|(idx, option)| {
                let value = option.clone();
                div()
                    .id(idx)
                    .px_2()
                    .py_1()
                    .truncate()
                    .cursor_pointer()
                    .when(selected.as_ref() == Some(option), |el| {
                        el.text_color(theme.accent)
                    })
                    .hover(move |style| style.bg(theme.hover))
                    .child(option.clone())
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.select(field, value.clone(), cx)),
                    )
            })),
    );

    labeled(
        label,
        theme,
        div()
            .relative()
            .child(button)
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
