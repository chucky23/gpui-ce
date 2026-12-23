//! Интеграционная проверка реального Metal offscreen readback и неактивирующего скрытого окна
//! (`Application::testing_background`, `show: false, focus: false`, `testing_render_offscreen`,
//! `testing_frame_snapshot`) на macOS (AC-04, AC-05, AC-06, AC-07).
//!
//! Запускается без test harness (`harness = false`), так как AppKit/`NSApplication` обязан
//! инициализироваться в главном потоке процесса.

#[cfg(not(all(target_os = "macos", feature = "testing-hooks")))]
fn main() {}

#[cfg(all(target_os = "macos", feature = "testing-hooks"))]
fn main() {
    macos_test::run();
}

#[cfg(all(target_os = "macos", feature = "testing-hooks"))]
mod macos_test {
    use std::sync::{Arc, Mutex};

    use gpui::{
        AppContext as _, Application, Bounds, Context, InteractiveElement as _, IntoElement,
        MacActivationPolicy, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent,
        OffscreenRenderRequest, ParentElement as _, PlatformInput, Render, RotateEvent,
        Styled as _, TouchPhase, Window, WindowAppearance, WindowBounds, WindowOptions, div, point,
        px, rgba, size, testing_current_activation_policy,
    };

    struct ColorToggleView {
        toggled: bool,
        modal_open: bool,
        last_rotation: Option<f32>,
    }

    impl Render for ColorToggleView {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let swatch_color = if self.toggled {
                rgba(0x1F8A_70FF)
            } else {
                rgba(0x285E_A0FF)
            };

            let mut root = div()
                .size_full()
                .bg(rgba(0x1C20_27FF))
                .on_rotate(cx.listener(|this, event: &RotateEvent, _window, _cx| {
                    this.last_rotation = Some(event.rotation);
                }))
                .child(
                    div()
                        .id("swatch-btn")
                        .debug_selector(|| "swatch-btn".to_string())
                        .absolute()
                        .left(px(20.))
                        .top(px(20.))
                        .w(px(160.))
                        .h(px(100.))
                        .bg(swatch_color)
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, _event, window, cx| {
                                this.toggled = !this.toggled;
                                window.refresh();
                                cx.notify();
                            }),
                        ),
                );

            if self.modal_open {
                root = root.child(
                    div()
                        .id("modal-overlay")
                        .debug_selector(|| "modal-overlay".to_string())
                        .occlude()
                        .absolute()
                        .left(px(0.))
                        .top(px(0.))
                        .w(px(320.))
                        .h(px(200.))
                        .bg(rgba(0x1013_18E0)),
                );
            }

            root
        }
    }

    pub(super) fn run() {
        let outcome: Arc<Mutex<Option<Result<(), String>>>> = Arc::new(Mutex::new(None));
        let outcome_clone = outcome.clone();

        Application::testing_background().run(move |cx| {
            let result = (|| -> Result<(), String> {
                // AC-05: политика активации обязана быть Prohibited (без Dock и захвата фокуса).
                let policy = testing_current_activation_policy();
                if policy != MacActivationPolicy::Prohibited {
                    return Err(format!(
                        "expected Prohibited activation policy, got {policy:?}"
                    ));
                }

                // AC-05 / AC-06: скрытое окно (`show: false, focus: false`) без показа на экране.
                let window_handle = cx
                    .open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                                point(px(100.), px(100.)),
                                size(px(320.), px(200.)),
                            ))),
                            focus: false,
                            show: false,
                            ..Default::default()
                        },
                        |_window, cx| {
                            cx.new(|_| ColorToggleView {
                                toggled: false,
                                modal_open: false,
                                last_rotation: None,
                            })
                        },
                    )
                    .map_err(|err| format!("open hidden window: {err}"))?;

                let any_window: gpui::AnyWindowHandle = window_handle.into();

                cx.update_window(any_window, |_, window, cx| -> Result<(), String> {
                    if window.is_window_active() {
                        return Err("hidden non-activating window must not be active".to_string());
                    }

                    // R2: безопасный `CGWindowID` на macOS без ручного objc в потребителе.
                    let native_window_id = window.testing_native_window_id();
                    if native_window_id.is_none_or(|id| id == 0) {
                        return Err(format!(
                            "expected positive native CGWindowID, got {native_window_id:?}"
                        ));
                    }

                    window.testing_set_scale_factor(Some(2.0));
                    let req = OffscreenRenderRequest {
                        scale_override: Some(2.0),
                        clear_alpha: 1.0,
                    };

                    // Кадр №1 (состояние A: #285EA0).
                    let frame_a = window
                        .testing_render_offscreen(cx, req)
                        .map_err(|err| format!("render frame A: {err}"))?;
                    if frame_a.frame_id < 1 {
                        return Err("frame_a.frame_id must be >= 1".to_string());
                    }
                    if frame_a.timing.cpu_draw_ns == 0
                        || frame_a.timing.metal_encode_ns == 0
                        || frame_a.timing.blit_readback_ns == 0
                    {
                        return Err(format!(
                            "expected non-zero OffscreenFrameTiming, got {:?}",
                            frame_a.timing
                        ));
                    }
                    if (frame_a.width, frame_a.height) != (640, 400) {
                        return Err(format!(
                            "expected 640x400 physical pixels at scale 2.0, got {}x{}",
                            frame_a.width, frame_a.height
                        ));
                    }

                    // Проверяем контрольный пиксель в центре `swatch-btn` (logical 100,70 -> physical 200,140).
                    let px_offset = ((140 * 640) + 200) * 4;
                    let pixel_a = &frame_a.rgba_pixels[px_offset..px_offset + 4];
                    if (pixel_a[0] as i16 - 0x28).abs() > 2
                        || (pixel_a[1] as i16 - 0x5E).abs() > 2
                        || (pixel_a[2] as i16 - 0xA0).abs() > 2
                        || pixel_a[3] != 0xFF
                    {
                        return Err(format!("unexpected frame A RGBA pixel: {pixel_a:?}"));
                    }

                    // AC-04: реальный hit-test ввод через `Window::testing_dispatch_input`.
                    let snap_before = window.testing_frame_snapshot();
                    let swatch = snap_before
                        .nodes
                        .iter()
                        .find(|node| node.stable_id == "swatch-btn")
                        .ok_or_else(|| "swatch-btn missing in snapshot".to_string())?;
                    if !swatch.receives_input || swatch.covered_by.is_some() {
                        return Err(format!("swatch-btn should be actionable: {swatch:?}"));
                    }

                    let click_point = swatch.bounds.center();
                    window.testing_dispatch_input(
                        PlatformInput::MouseDown(MouseDownEvent {
                            button: MouseButton::Left,
                            position: click_point,
                            modifiers: Modifiers::none(),
                            click_count: 1,
                            first_mouse: false,
                        }),
                        cx,
                    );
                    window.testing_dispatch_input(
                        PlatformInput::MouseUp(MouseUpEvent {
                            button: MouseButton::Left,
                            position: click_point,
                            modifiers: Modifiers::none(),
                            click_count: 1,
                        }),
                        cx,
                    );

                    // Кадр №2 (состояние B: #1F8A70), проверяем монотонный frame_id и отсутствие stale-кадра.
                    let frame_b = window
                        .testing_render_offscreen(cx, req)
                        .map_err(|err| format!("render frame B: {err}"))?;
                    if frame_b.frame_id <= frame_a.frame_id {
                        return Err(format!(
                            "expected frame_b.frame_id > frame_a.frame_id ({} <= {})",
                            frame_b.frame_id, frame_a.frame_id
                        ));
                    }
                    let pixel_b = &frame_b.rgba_pixels[px_offset..px_offset + 4];
                    if (pixel_b[0] as i16 - 0x1F).abs() > 2
                        || (pixel_b[1] as i16 - 0x8A).abs() > 2
                        || (pixel_b[2] as i16 - 0x70).abs() > 2
                        || pixel_b[3] != 0xFF
                    {
                        return Err(format!("unexpected frame B RGBA pixel: {pixel_b:?}"));
                    }

                    Ok(())
                })
                .map_err(|err| format!("window update: {err}"))??;

                // Проверяем перекрытие `occlude()` в живом окне.
                window_handle
                    .update(cx, |view, window, cx| {
                        view.modal_open = true;
                        window.refresh();
                        cx.notify();
                    })
                    .map_err(|err| format!("open modal: {err}"))?;

                cx.update_window(any_window, |_, window, cx| -> Result<(), String> {
                    window.testing_draw_now(cx);
                    let snap_modal = window.testing_frame_snapshot();
                    let swatch_occluded = snap_modal
                        .nodes
                        .iter()
                        .find(|node| node.stable_id == "swatch-btn")
                        .ok_or_else(|| "swatch-btn missing after modal open".to_string())?;
                    if swatch_occluded.receives_input
                        || swatch_occluded.covered_by.as_deref() != Some("modal-overlay")
                    {
                        return Err(format!(
                            "expected swatch-btn covered by modal-overlay, got {swatch_occluded:?}"
                        ));
                    }

                    // Проверяем, что `testing_draw_now` дренирует `on_next_frame` на скрытом окне
                    // без CVDisplayLink, поддерживает реэнтерабельную регистрацию и освобождает
                    // захваченные ссылки Entity/Rc.
                    let callback_runs = std::rc::Rc::new(std::cell::Cell::new(0_usize));
                    let nested_runs = std::rc::Rc::new(std::cell::Cell::new(0_usize));
                    let retained_guard = std::rc::Rc::new(());
                    let weak_guard = std::rc::Rc::downgrade(&retained_guard);

                    let callback_runs_for_cb = callback_runs.clone();
                    let nested_runs_for_cb = nested_runs.clone();
                    window.on_next_frame(move |window, _cx| {
                        let _held = retained_guard;
                        callback_runs_for_cb.set(callback_runs_for_cb.get() + 1);
                        window.on_next_frame(move |_window, _cx| {
                            nested_runs_for_cb.set(nested_runs_for_cb.get() + 1);
                        });
                    });

                    window.testing_draw_now(cx);
                    if callback_runs.get() != 1 || nested_runs.get() != 0 {
                        return Err(format!(
                            "expected first testing_draw_now to run queued callback once without running nested callback yet (got outer={}, nested={})",
                            callback_runs.get(),
                            nested_runs.get()
                        ));
                    }
                    if weak_guard.upgrade().is_some() {
                        return Err(
                            "on_next_frame closure remained retained after testing_draw_now"
                                .to_string(),
                        );
                    }

                    window.testing_draw_now(cx);
                    if nested_runs.get() != 1 {
                        return Err(format!(
                            "expected second testing_draw_now to drain nested on_next_frame callback (got nested={})",
                            nested_runs.get()
                        ));
                    }

                    // R2: синхронные `testing_set_viewport_size` и `testing_set_appearance_override`.
                    let appearance_changes = std::rc::Rc::new(std::cell::Cell::new(0_usize));
                    let appearance_changes_for_cb = appearance_changes.clone();
                    let _appearance_sub = window.observe_window_appearance(move |_window, _cx| {
                        appearance_changes_for_cb.set(appearance_changes_for_cb.get() + 1);
                    });
                    window.testing_set_appearance_override(Some(WindowAppearance::Dark), cx);
                    if window.appearance() != WindowAppearance::Dark
                        || appearance_changes.get() != 1
                    {
                        return Err(format!(
                            "expected Dark appearance override with 1 notification, got {:?} ({})",
                            window.appearance(),
                            appearance_changes.get()
                        ));
                    }
                    window.testing_set_appearance_override(Some(WindowAppearance::Light), cx);
                    if window.appearance() != WindowAppearance::Light
                        || appearance_changes.get() != 2
                    {
                        return Err(format!(
                            "expected Light appearance override with 2 notifications, got {:?} ({})",
                            window.appearance(),
                            appearance_changes.get()
                        ));
                    }

                    window.testing_set_viewport_size(size(px(400.), px(240.)), cx);
                    let resized_frame = window
                        .testing_render_offscreen(
                            cx,
                            OffscreenRenderRequest {
                                scale_override: Some(2.0),
                                clear_alpha: 1.0,
                            },
                        )
                        .map_err(|err| format!("render resized frame: {err}"))?;
                    if (resized_frame.width, resized_frame.height) != (800, 480) {
                        return Err(format!(
                            "expected 800x480 after testing_set_viewport_size(400x240) at 2x, got {}x{}",
                            resized_frame.width, resized_frame.height
                        ));
                    }

                    // R6: сквозная маршрутизация `RotateEvent` через `testing_dispatch_input`
                    // (точка (360, 220) лежит в новом viewport 400x240 вне перекрывающего modal-overlay 320x200).
                    window.testing_dispatch_input(
                        PlatformInput::Rotate(RotateEvent {
                            position: point(px(360.), px(220.)),
                            rotation: 22.5,
                            modifiers: Modifiers::none(),
                            touch_phase: TouchPhase::Moved,
                        }),
                        cx,
                    );

                    Ok(())
                })
                .map_err(|err| format!("modal snapshot: {err}"))??;

                let observed_rotation = window_handle
                    .update(cx, |view, _window, _cx| view.last_rotation)
                    .map_err(|err| format!("read rotation: {err}"))?;
                if observed_rotation != Some(22.5) {
                    return Err(format!(
                        "expected RotateEvent rotation 22.5, got {observed_rotation:?}"
                    ));
                }

                // R5: многократный перезапуск `frame_trace` (>= 3 циклов) в одном процессе.
                #[cfg(feature = "frame-trace")]
                {
                    use gpui::frame_trace::{self, FrameTraceCaptureLevel, FrameTraceEventKind};
                    for cycle in 1..=3_u64 {
                        if !frame_trace::start_session(
                            32,
                            FrameTraceCaptureLevel::Detailed,
                            1000 + cycle,
                        ) {
                            return Err(format!("frame_trace start_session failed on cycle {cycle}"));
                        }
                        if !frame_trace::is_active() {
                            return Err(format!("frame_trace not active on cycle {cycle}"));
                        }
                        let Some(snapshot) = frame_trace::stop_and_snapshot() else {
                            return Err(format!("frame_trace stop_and_snapshot returned None on cycle {cycle}"));
                        };
                        if snapshot.run_id_hash != 1000 + cycle
                            || snapshot.events.first().map(|event| event.kind)
                                != Some(FrameTraceEventKind::TraceStarted)
                            || snapshot.events.last().map(|event| event.kind)
                                != Some(FrameTraceEventKind::TraceStopped)
                        {
                            return Err(format!(
                                "unexpected frame_trace snapshot on cycle {cycle}: {snapshot:?}"
                            ));
                        }
                    }
                }

                // Проверяем групповую непрозрачность (TargetStack): внутри `.opacity(0.5)`
                // непрозрачный синий квадрат поверх непрозрачного красного на белом фоне обязан
                // давать чистый 50% синий (128, 128, 255) БЕЗ просвечивания красного.
                struct GroupOpacityView;
                impl Render for GroupOpacityView {
                    fn render(
                        &mut self,
                        _window: &mut Window,
                        _cx: &mut Context<Self>,
                    ) -> impl IntoElement {
                        div()
                            .size_full()
                            .bg(gpui::rgb(0xFFFFFF))
                            .child(
                                div()
                                    .size(px(120.0))
                                    .opacity(0.5)
                                    .bg(gpui::rgb(0xFF0000))
                                    .child(div().size_full().bg(gpui::rgb(0x0000FF))),
                            )
                    }
                }

                let opacity_window = cx
                    .open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                                point(px(0.0), px(0.0)),
                                size(px(160.0), px(120.0)),
                            ))),
                            show: false,
                            focus: false,
                            ..Default::default()
                        },
                        |_window, cx| cx.new(|_| GroupOpacityView),
                    )
                    .map_err(|err| format!("open group opacity window: {err}"))?;
                let opacity_any: gpui::AnyWindowHandle = opacity_window.into();
                cx.update_window(opacity_any, |_, window, cx| -> Result<(), String> {
                    let frame = window
                        .testing_render_offscreen(
                            cx,
                            OffscreenRenderRequest {
                                scale_override: Some(1.0),
                                clear_alpha: 1.0,
                            },
                        )
                        .map_err(|err| format!("render group opacity frame: {err}"))?;
                    let px_offset = (60 * frame.width as usize + 60) * 4;
                    let pixel = &frame.rgba_pixels[px_offset..px_offset + 4];
                    if (pixel[0] as i16 - 128).abs() > 3
                        || (pixel[1] as i16 - 128).abs() > 3
                        || (pixel[2] as i16 - 255).abs() > 3
                        || pixel[3] != 255
                        || (pixel[0] as i16 - pixel[1] as i16).abs() > 2
                    {
                        return Err(format!(
                            "group opacity bleed-through detected, expected ~(128,128,255,255), got {pixel:?}"
                        ));
                    }
                    Ok(())
                })
                .map_err(|err| format!("group opacity update: {err}"))??;

                // Проверяем Clip fade (`clip_fade_left(20px)`): чёрный контент на белом фоне
                // плавно уходит от белого у левого края к серому на 10 px и к чёрному на 30 px.
                struct ClipFadeView;
                impl Render for ClipFadeView {
                    fn render(
                        &mut self,
                        _window: &mut Window,
                        _cx: &mut Context<Self>,
                    ) -> impl IntoElement {
                        div().size_full().bg(gpui::rgb(0xFFFFFF)).child(
                            div()
                                .size(px(120.0))
                                .clip_fade_left(px(20.0))
                                .child(div().size_full().bg(gpui::rgb(0x000000))),
                        )
                    }
                }

                let fade_window = cx
                    .open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                                point(px(0.0), px(0.0)),
                                size(px(120.0), px(80.0)),
                            ))),
                            show: false,
                            focus: false,
                            ..Default::default()
                        },
                        |_window, cx| cx.new(|_| ClipFadeView),
                    )
                    .map_err(|err| format!("open clip fade window: {err}"))?;
                let fade_any: gpui::AnyWindowHandle = fade_window.into();
                cx.update_window(fade_any, |_, window, cx| -> Result<(), String> {
                    let frame = window
                        .testing_render_offscreen(
                            cx,
                            OffscreenRenderRequest {
                                scale_override: Some(1.0),
                                clear_alpha: 1.0,
                            },
                        )
                        .map_err(|err| format!("render clip fade frame: {err}"))?;
                    let px_at = |x: usize| {
                        let off = (40 * frame.width as usize + x) * 4;
                        frame.rgba_pixels[off]
                    };
                    let edge = px_at(0);
                    let mid = px_at(10);
                    let solid = px_at(30);
                    if edge < 235 || !(105..=150).contains(&mid) || solid > 5 {
                        return Err(format!(
                            "unexpected clip fade ramp: edge={edge}, mid={mid}, solid={solid}"
                        ));
                    }
                    Ok(())
                })
                .map_err(|err| format!("clip fade update: {err}"))??;

                Ok(())
            })();

            match result {
                Ok(()) => {
                    println!(
                        "testing_hooks_metal: PASS (AC-04 hit-test+occlude, AC-05 Prohibited, AC-06 hidden window, AC-07 Metal offscreen #285EA0 -> #1F8A70)"
                    );
                }
                Err(err) => {
                    eprintln!("testing_hooks_metal: FAIL: {err}");
                    std::process::exit(1);
                }
            }
            if let Ok(mut slot) = outcome_clone.lock() {
                *slot = Some(Ok(()));
            }
            cx.quit();
        });

        let final_result = outcome
            .lock()
            .expect("outcome lock")
            .take()
            .expect("application callback did not execute");
        assert!(
            final_result.is_ok(),
            "hidden background Metal test failed: {:?}",
            final_result
        );
        println!(
            "testing_hooks_metal: PASS (AC-04 hit-test+occlude, AC-05 Prohibited, AC-06 hidden window, AC-07 Metal offscreen #285EA0 -> #1F8A70)"
        );
    }
}
