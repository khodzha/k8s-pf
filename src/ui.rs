use gpui::{
    div, prelude::*, px, rgb, size, App, Application, Bounds, Context, FontWeight, TitlebarOptions,
    Window, WindowBounds, WindowOptions,
};

struct Row {
    checked: bool,
    name: &'static str,
    port: u16,
}

struct ForwardsView {
    rows: Vec<Row>,
}

impl Render for ForwardsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let border = rgb(0xd0d0d0);
        let row = || {
            div()
                .flex()
                .items_center()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(border)
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0xffffff))
            .text_color(rgb(0x202020))
            .child(
                row()
                    .font_weight(FontWeight::BOLD)
                    .child(div().w_8())
                    .child(div().flex_1().child("Name"))
                    .child(div().w_24().child("Port")),
            )
            .children(self.rows.iter().enumerate().map(|(idx, r)| {
                row()
                    .child(
                        div().w_8().child(
                            div()
                                .id(idx)
                                .size_4()
                                .border_1()
                                .border_color(rgb(0x606060))
                                .when(r.checked, |el| el.bg(rgb(0x3584e4)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.rows[idx].checked ^= true;
                                    cx.notify();
                                })),
                        ),
                    )
                    .child(div().flex_1().child(r.name))
                    .child(div().w_24().child(r.port.to_string()))
            }))
    }
}

pub fn run() {
    let (jh, shutdown) = crate::k8s::start();
    let mut jh = Some(jh);

    Application::new().run(move |cx: &mut App| {
        // Runs on every platform, unlike code placed after `run`, which macOS never reaches.
        cx.on_app_quit(move |_| {
            if shutdown.send(true).is_err() {
                tracing::warn!(
                    "K8s loop was already dropped by the time we sent shutdown notification"
                );
            }

            if let Some(Err(e)) = jh.take().map(|jh| jh.join()) {
                tracing::error!(error = ?e, "K8s handler failed");
            }

            async {}
        })
        .detach();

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
            |_, cx| {
                cx.new(|_| ForwardsView {
                    rows: ["Learn Qt", "Learn Rust", "Conquer the world"]
                        .into_iter()
                        .map(|name| Row {
                            checked: false,
                            name,
                            port: 5432,
                        })
                        .collect(),
                })
            },
        )
        .expect("Failed to open window");
        cx.activate(true);
    });
}
