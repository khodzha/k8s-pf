use std::collections::HashMap;
use std::future::Future;

use gpui::{
    div, prelude::*, px, rgb, size, App, Application, Bounds, Context, Div, ElementId, FocusHandle,
    FontWeight, KeyDownEvent, SharedString, Stateful, TitlebarOptions, Window, WindowBounds,
    WindowOptions,
};

use crate::k8s::config::{self, Config, InnerConfig};
use crate::k8s::{Forward, K8s};

const BORDER: u32 = 0xd0d0d0;
const HOVER: u32 = 0xeeeeee;
const MUTED: u32 = 0x707070;
const ERROR: u32 = 0xc01c28;
const ACCENT: u32 = 0x3584e4;

struct Row {
    /// Stable across removals, unlike the position in `rows`.
    id: usize,
    config: Config,
    /// Why the forward could not be started.
    error: Option<SharedString>,
    /// Dropping the row stops the forward.
    _forward: Forward,
}

#[derive(Clone, Copy, PartialEq)]
enum Field {
    Context,
    Namespace,
    Pod,
}

enum Status {
    None,
    /// Holds what is being loaded, e.g. "namespaces".
    Loading(&'static str),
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
    error: Option<SharedString>,
}

impl ForwardsView {
    fn new(cx: &mut Context<Self>) -> Self {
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
            error: None,
            _forward: forward,
        });

        cx.spawn(async move |this, cx| {
            if let Err(e) = started.await {
                tracing::error!("Failed to start forward: {e:#}");
                this.update(cx, |this, cx| {
                    // The row may have been removed in the meantime.
                    if let Some(row) = this.rows.iter_mut().find(|row| row.id == id) {
                        row.error = Some(describe(&e));
                        cx.notify();
                    }
                })
                .ok();
            }
        })
        .detach();
    }

    /// Deletes the forward from the config file, then stops and unlists it.
    fn remove(&mut self, id: usize, cx: &mut Context<Self>) {
        let Some(idx) = self.rows.iter().position(|row| row.id == id) else {
            return;
        };
        match config::remove_forward(&self.rows[idx].config.0) {
            Ok(()) => {
                self.rows.remove(idx);
            }
            Err(e) => {
                tracing::error!("Failed to remove forward: {e:#}");
                self.rows[idx].error = Some(describe(&e));
            }
        }
        cx.notify();
    }

    fn open_form(&mut self, cx: &mut Context<Self>) {
        let Some(k8s) = &self.k8s else { return };
        let contexts = k8s.contexts();
        // Start from the context kubectl would use.
        let preselected = k8s.current_context().or_else(|| only(&contexts));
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
                self.load("namespaces", task, Self::set_namespaces, cx);
            }
            Field::Namespace => {
                let Some(context) = form.context.clone() else {
                    return;
                };
                form.pods.clear();
                form.namespace = Some(value.clone());
                let task = k8s.pods(context, value);
                self.load("pods", task, Self::set_pods, cx);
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
        what: &'static str,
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

    fn render_form(&self, form: &AddForm, cx: &Context<Self>) -> Div {
        let status = match &form.status {
            Status::None => None,
            Status::Loading(what) => Some(
                div()
                    .text_color(rgb(MUTED))
                    .child(format!("Loading {what}…")),
            ),
            Status::Error(e) => Some(div().text_color(rgb(ERROR)).child(e.clone())),
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .border_t_1()
            .border_color(rgb(BORDER))
            .child(div().font_weight(FontWeight::BOLD).child("Add forward"))
            .child(dropdown(
                Field::Context,
                "Context",
                &form.context,
                &form.contexts,
                form,
                cx,
            ))
            .child(dropdown(
                Field::Namespace,
                "Namespace",
                &form.namespace,
                &form.namespaces,
                form,
                cx,
            ))
            .child(dropdown(Field::Pod, "Pod", &form.pod, &form.pods, form, cx))
            .child(port_field(
                "Pod port",
                &form.pod_port,
                &form.pod_port_focus,
                |form| &mut form.pod_port,
                cx,
            ))
            .child(port_field(
                "Local port",
                &form.local_port,
                &form.local_port_focus,
                |form| &mut form.local_port,
                cx,
            ))
            .children(status)
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("submit", "Add")
                            .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                    )
                    .child(
                        button("cancel", "Cancel").on_click(cx.listener(|this, _, _, cx| {
                            this.form = None;
                            cx.notify();
                        })),
                    ),
            )
    }
}

impl Render for ForwardsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0xffffff))
            .text_color(rgb(0x202020))
            .text_sm()
            .child(
                cells("Context", "Pod", "Local port", "Pod port", div())
                    .font_weight(FontWeight::BOLD)
                    .border_b_1()
                    .border_color(rgb(BORDER)),
            )
            .child(
                div()
                    .id("forwards")
                    .flex_1()
                    .overflow_y_scroll()
                    .when(self.rows.is_empty() && self.error.is_none(), |el| {
                        el.child(
                            div()
                                .p_2()
                                .text_color(rgb(MUTED))
                                .child("No forwards set up"),
                        )
                    })
                    .children(self.rows.iter().map(|row| {
                        let config = &row.config.0;
                        let id = row.id;
                        div()
                            .border_b_1()
                            .border_color(rgb(BORDER))
                            .child(cells(
                                config.context.clone(),
                                row.config.podspec(),
                                config.local_port.to_string(),
                                config.pod_port.to_string(),
                                button(("remove", id), "Remove").on_click(
                                    cx.listener(move |this, _, _, cx| this.remove(id, cx)),
                                ),
                            ))
                            .children(
                                row.error
                                    .clone()
                                    .map(|e| div().px_2().pb_1().text_color(rgb(ERROR)).child(e)),
                            )
                    })),
            )
            .children(
                self.error
                    .clone()
                    .map(|e| div().p_2().text_color(rgb(ERROR)).child(e)),
            )
            .children(self.form.as_ref().map(|form| self.render_form(form, cx)))
            .when(self.form.is_none() && self.k8s.is_some(), |el| {
                el.child(
                    div().flex().p_2().child(
                        button("add", "Add forward")
                            .on_click(cx.listener(|this, _, _, cx| this.open_form(cx))),
                    ),
                )
            })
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

fn cells(
    context: impl IntoElement,
    pod: impl IntoElement,
    local_port: impl IntoElement,
    pod_port: impl IntoElement,
    action: impl IntoElement,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .child(div().flex_1().child(context))
        .child(div().flex_1().child(pod))
        .child(div().w_24().child(local_port))
        .child(div().w_24().child(pod_port))
        .child(div().w_24().flex().justify_end().child(action))
}

fn button(id: impl Into<ElementId>, label: &'static str) -> Stateful<Div> {
    div()
        .id(id)
        .px_3()
        .py_1()
        .border_1()
        .border_color(rgb(BORDER))
        .rounded_md()
        .cursor_pointer()
        .hover(|style| style.bg(rgb(HOVER)))
        .child(label)
}

fn dropdown(
    field: Field,
    label: &'static str,
    selected: &Option<String>,
    options: &[String],
    form: &AddForm,
    cx: &Context<ForwardsView>,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(div().w_24().child(label))
                .child(
                    div()
                        .id(("dropdown", field as usize))
                        .flex_1()
                        .px_2()
                        .py_1()
                        .border_1()
                        .border_color(rgb(BORDER))
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(HOVER)))
                        .child(selected.clone().unwrap_or_else(|| "Select…".into()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(form) = &mut this.form {
                                form.open = (form.open != Some(field)).then_some(field);
                                cx.notify();
                            }
                        })),
                ),
        )
        .when(form.open == Some(field), |el| {
            el.child(
                div()
                    .id(("options", field as usize))
                    // Lines the list up with the button: label width plus the gap.
                    .ml(px(104.))
                    .max_h(px(160.))
                    .overflow_y_scroll()
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_md()
                    .when(options.is_empty(), |el| {
                        el.child(
                            div()
                                .px_2()
                                .py_1()
                                .text_color(rgb(MUTED))
                                .child("Nothing to select"),
                        )
                    })
                    .children(options.iter().enumerate().map(|(idx, option)| {
                        let value = option.clone();
                        div()
                            .id(idx)
                            .px_2()
                            .py_1()
                            .cursor_pointer()
                            .hover(|style| style.bg(rgb(HOVER)))
                            .child(option.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select(field, value.clone(), cx)
                            }))
                    })),
            )
        })
}

fn port_field(
    label: &'static str,
    value: &str,
    focus: &FocusHandle,
    text: fn(&mut AddForm) -> &mut String,
    cx: &Context<ForwardsView>,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(div().w_24().child(label))
        .child(
            div()
                .id(label)
                .track_focus(focus)
                .w_24()
                .h_7()
                .px_2()
                .py_1()
                .border_1()
                .border_color(rgb(BORDER))
                .rounded_md()
                .focus(|style| style.border_color(rgb(ACCENT)))
                .child(value.to_owned())
                // shortcut: digits and backspace only, no cursor, selection or paste;
                // swap in a real text input if a free-text field is ever needed.
                .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
                    let Some(form) = &mut this.form else { return };
                    let text = text(form);
                    match event.keystroke.key.as_str() {
                        "backspace" => {
                            text.pop();
                        }
                        key if text.len() < 5 && matches!(key.as_bytes(), [b'0'..=b'9']) => {
                            text.push_str(key)
                        }
                        _ => return,
                    }
                    cx.notify();
                })),
        )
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
                titlebar: Some(TitlebarOptions {
                    title: Some("K8S PF".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            |_, cx| cx.new(ForwardsView::new),
        )
        .expect("Failed to open window");
        cx.activate(true);
    });
}
