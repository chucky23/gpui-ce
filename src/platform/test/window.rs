use crate::{
    AnyWindowHandle, AtlasKey, AtlasTextureId, AtlasTile, Bounds, Capslock, DispatchEventResult,
    FileDropEvent, GpuSpecs, Modifiers, Pixels, Platform, PlatformAtlas, PlatformDisplay,
    PlatformInput, PlatformInputHandler, PlatformWindow, Point, PromptButton, RequestFrameOptions,
    Size, TestPlatform, TileId, WindowAppearance, WindowBackgroundAppearance, WindowBounds,
    WindowControlArea, WindowParams,
};
use collections::HashMap;
use parking_lot::Mutex;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};
use std::{
    rc::{Rc, Weak},
    sync::{self, Arc},
};

pub(crate) struct TestWindowState {
    pub(crate) bounds: Bounds<Pixels>,
    pub(crate) handle: AnyWindowHandle,
    display: Rc<dyn PlatformDisplay>,
    pub(crate) title: Option<String>,
    pub(crate) edited: bool,
    platform: Weak<TestPlatform>,
    sprite_atlas: Arc<dyn PlatformAtlas>,
    pub(crate) should_close_handler: Option<Box<dyn FnMut() -> bool>>,
    hit_test_window_control_callback: Option<Box<dyn FnMut() -> Option<WindowControlArea>>>,
    input_callback: Option<Box<dyn FnMut(PlatformInput) -> DispatchEventResult>>,
    active_status_change_callback: Option<Box<dyn FnMut(bool)>>,
    hover_status_change_callback: Option<Box<dyn FnMut(bool)>>,
    resize_callback: Option<Box<dyn FnMut(Size<Pixels>, f32)>>,
    moved_callback: Option<Box<dyn FnMut()>>,
    appearance_changed_callback: Option<Box<dyn FnMut()>>,
    input_handler: Option<PlatformInputHandler>,
    is_fullscreen: bool,
    is_active: bool,
    visible: bool,
    mouse_position: Point<Pixels>,
    modifiers: Modifiers,
    capslock: Capslock,
    scale_factor_override: Option<f32>,
    appearance_override: Option<WindowAppearance>,
    accessibility_tree: Option<accesskit::TreeUpdate>,
}

#[derive(Clone)]
pub(crate) struct TestWindow(pub(crate) Rc<Mutex<TestWindowState>>);

impl HasWindowHandle for TestWindow {
    fn window_handle(
        &self,
    ) -> Result<raw_window_handle::WindowHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::NotSupported)
    }
}

impl HasDisplayHandle for TestWindow {
    fn display_handle(
        &self,
    ) -> Result<raw_window_handle::DisplayHandle<'_>, raw_window_handle::HandleError> {
        Err(raw_window_handle::HandleError::NotSupported)
    }
}

impl TestWindow {
    pub fn new(
        handle: AnyWindowHandle,
        params: WindowParams,
        platform: Weak<TestPlatform>,
        display: Rc<dyn PlatformDisplay>,
    ) -> Self {
        Self(Rc::new(Mutex::new(TestWindowState {
            bounds: params.bounds,
            display,
            platform,
            handle,
            sprite_atlas: Arc::new(TestAtlas::new()),
            title: Default::default(),
            edited: false,
            should_close_handler: None,
            hit_test_window_control_callback: None,
            input_callback: None,
            active_status_change_callback: None,
            hover_status_change_callback: None,
            resize_callback: None,
            moved_callback: None,
            appearance_changed_callback: None,
            input_handler: None,
            is_fullscreen: false,
            is_active: false,
            visible: params.show,
            mouse_position: Point::default(),
            modifiers: Modifiers::default(),
            capslock: Capslock::default(),
            scale_factor_override: None,
            appearance_override: None,
            accessibility_tree: None,
        })))
    }

    pub fn is_visible(&self) -> bool {
        self.0.lock().visible
    }

    pub fn simulate_resize(&mut self, size: Size<Pixels>) {
        let scale_factor = self.scale_factor();
        let mut lock = self.0.lock();
        lock.bounds.size = size;
        let Some(mut callback) = lock.resize_callback.take() else {
            return;
        };
        drop(lock);
        callback(size, scale_factor);
        self.0.lock().resize_callback = Some(callback);
    }

    pub(crate) fn simulate_active_status_change(&self, active: bool) {
        let mut lock = self.0.lock();
        lock.is_active = active;
        let Some(mut callback) = lock.active_status_change_callback.take() else {
            return;
        };
        drop(lock);
        callback(active);
        self.0.lock().active_status_change_callback = Some(callback);
    }

    pub(crate) fn testing_set_scale_factor_override(&self, scale: Option<f32>) {
        let validated = scale.filter(|value| value.is_finite() && *value > 0.0);
        let (size, new_scale, callback) = {
            let mut lock = self.0.lock();
            lock.scale_factor_override = validated;
            (
                lock.bounds.size,
                lock.scale_factor_override.unwrap_or(2.0),
                lock.resize_callback.take(),
            )
        };
        if let Some(mut callback) = callback {
            callback(size, new_scale);
            self.0.lock().resize_callback = Some(callback);
        }
    }

    pub(crate) fn testing_set_appearance_override(&self, appearance: Option<WindowAppearance>) {
        let callback = {
            let mut lock = self.0.lock();
            lock.appearance_override = appearance;
            lock.appearance_changed_callback.take()
        };
        if let Some(mut callback) = callback {
            callback();
            self.0.lock().appearance_changed_callback = Some(callback);
        }
    }

    pub(crate) fn testing_accessibility_tree(&self) -> Option<accesskit::TreeUpdate> {
        self.0.lock().accessibility_tree.clone()
    }

    pub fn simulate_input(&mut self, event: PlatformInput) -> bool {
        let mut lock = self.0.lock();
        match &event {
            PlatformInput::KeyDown(key_down) => {
                lock.modifiers = key_down.keystroke.modifiers;
            }
            PlatformInput::KeyUp(key_up) => {
                lock.modifiers = key_up.keystroke.modifiers;
            }
            PlatformInput::ModifiersChanged(changed) => {
                lock.modifiers = changed.modifiers;
                lock.capslock = changed.capslock;
            }
            PlatformInput::MouseDown(mouse_down) => {
                lock.mouse_position = mouse_down.position;
                lock.modifiers = mouse_down.modifiers;
            }
            PlatformInput::MouseUp(mouse_up) => {
                lock.mouse_position = mouse_up.position;
                lock.modifiers = mouse_up.modifiers;
            }
            PlatformInput::MousePressure(pressure) => {
                lock.mouse_position = pressure.position;
                lock.modifiers = pressure.modifiers;
            }
            PlatformInput::MouseMove(mouse_move) => {
                lock.mouse_position = mouse_move.position;
                lock.modifiers = mouse_move.modifiers;
            }
            PlatformInput::MouseExited(mouse_exited) => {
                lock.mouse_position = mouse_exited.position;
                lock.modifiers = mouse_exited.modifiers;
            }
            PlatformInput::ScrollWheel(scroll) => {
                lock.mouse_position = scroll.position;
                lock.modifiers = scroll.modifiers;
            }
            PlatformInput::Magnify(magnify) => {
                lock.mouse_position = magnify.position;
                lock.modifiers = magnify.modifiers;
            }
            PlatformInput::Rotate(rotate) => {
                lock.mouse_position = rotate.position;
                lock.modifiers = rotate.modifiers;
            }
            PlatformInput::FileDrop(file_drop) => match file_drop {
                FileDropEvent::Entered { position, .. }
                | FileDropEvent::Pending { position }
                | FileDropEvent::Submit { position } => {
                    lock.mouse_position = *position;
                }
                FileDropEvent::Exited => {}
            },
        }
        let Some(mut callback) = lock.input_callback.take() else {
            return false;
        };
        drop(lock);
        let result = callback(event);
        self.0.lock().input_callback = Some(callback);
        !result.propagate
    }
}

impl PlatformWindow for TestWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.0.lock().bounds
    }

    fn window_bounds(&self) -> WindowBounds {
        WindowBounds::Windowed(self.bounds())
    }

    fn is_maximized(&self) -> bool {
        false
    }

    fn content_size(&self) -> Size<Pixels> {
        self.bounds().size
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let (scale_factor, platform) = {
            let mut lock = self.0.lock();
            lock.bounds.size = size;
            (
                lock.scale_factor_override.unwrap_or(2.0),
                lock.platform.upgrade(),
            )
        };
        if let Some(platform) = platform {
            let window = self.clone();
            platform
                .foreground_executor()
                .spawn(async move {
                    let callback = window.0.lock().resize_callback.take();
                    if let Some(mut callback) = callback {
                        callback(size, scale_factor);
                        window.0.lock().resize_callback = Some(callback);
                    }
                })
                .detach();
        }
    }

    fn scale_factor(&self) -> f32 {
        self.0.lock().scale_factor_override.unwrap_or(2.0)
    }

    fn appearance(&self) -> WindowAppearance {
        let lock = self.0.lock();
        if let Some(appearance) = lock.appearance_override {
            return appearance;
        }
        lock.platform
            .upgrade()
            .map_or(WindowAppearance::Light, |platform| {
                platform.window_appearance()
            })
    }

    fn display(&self) -> Option<std::rc::Rc<dyn crate::PlatformDisplay>> {
        Some(self.0.lock().display.clone())
    }

    fn mouse_position(&self) -> Point<Pixels> {
        self.0.lock().mouse_position
    }

    fn modifiers(&self) -> crate::Modifiers {
        self.0.lock().modifiers
    }

    fn capslock(&self) -> crate::Capslock {
        self.0.lock().capslock
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.0.lock().input_handler = Some(input_handler);
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.0.lock().input_handler.take()
    }

    fn prompt(
        &self,
        _level: crate::PromptLevel,
        msg: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
    ) -> Option<futures::channel::oneshot::Receiver<usize>> {
        Some(
            self.0
                .lock()
                .platform
                .upgrade()
                .expect("platform dropped")
                .prompt(msg, detail, answers),
        )
    }

    fn activate(&self) {
        self.0
            .lock()
            .platform
            .upgrade()
            .unwrap()
            .set_active_window(Some(self.clone()))
    }

    fn is_active(&self) -> bool {
        self.0.lock().is_active
    }

    fn is_hovered(&self) -> bool {
        false
    }

    fn set_visible(&self, visible: bool) {
        self.0.lock().visible = visible;
    }

    fn set_title(&mut self, title: &str) {
        self.0.lock().title = Some(title.to_owned());
    }

    fn set_app_id(&mut self, _app_id: &str) {}

    fn set_background_appearance(&self, _background: WindowBackgroundAppearance) {}

    fn set_edited(&mut self, edited: bool) {
        self.0.lock().edited = edited;
    }

    fn show_character_palette(&self) {
        unimplemented!()
    }

    fn minimize(&self) {
        unimplemented!()
    }

    fn zoom(&self) {
        unimplemented!()
    }

    fn toggle_fullscreen(&self) {
        let mut lock = self.0.lock();
        lock.is_fullscreen = !lock.is_fullscreen;
    }

    fn is_fullscreen(&self) -> bool {
        self.0.lock().is_fullscreen
    }

    fn on_request_frame(&self, _callback: Box<dyn FnMut(RequestFrameOptions)>) {}

    fn on_input(&self, callback: Box<dyn FnMut(crate::PlatformInput) -> DispatchEventResult>) {
        self.0.lock().input_callback = Some(callback)
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.lock().active_status_change_callback = Some(callback)
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.0.lock().hover_status_change_callback = Some(callback)
    }

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.0.lock().resize_callback = Some(callback)
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().moved_callback = Some(callback)
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.0.lock().should_close_handler = Some(callback);
    }

    fn on_close(&self, _callback: Box<dyn FnOnce()>) {}

    fn on_hit_test_window_control(&self, callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
        self.0.lock().hit_test_window_control_callback = Some(callback);
    }

    fn update_accessibility(&self, tree: accesskit::TreeUpdate) {
        self.0.lock().accessibility_tree = Some(tree);
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.0.lock().appearance_changed_callback = Some(callback);
    }

    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    fn testing_set_scale_factor_override(&self, scale: Option<f32>) {
        self.0.lock().scale_factor_override =
            scale.filter(|value| value.is_finite() && *value > 0.0);
    }

    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    fn testing_set_appearance_override(&self, appearance: Option<WindowAppearance>) {
        self.0.lock().appearance_override = appearance;
    }

    #[cfg(feature = "testing-hooks")]
    fn testing_set_viewport_size_override(&self, size: Option<Size<Pixels>>) {
        if let Some(size) = size.filter(|value| {
            value.width.0.is_finite()
                && value.height.0.is_finite()
                && value.width.0 > 0.0
                && value.height.0 > 0.0
        }) {
            self.0.lock().bounds.size = size;
        }
    }

    #[cfg(any(test, feature = "test-support", feature = "testing-hooks"))]
    fn testing_accessibility_tree(&self) -> Option<accesskit::TreeUpdate> {
        self.0.lock().accessibility_tree.clone()
    }

    fn draw(&self, _scene: &crate::Scene) {}

    fn sprite_atlas(&self) -> sync::Arc<dyn crate::PlatformAtlas> {
        self.0.lock().sprite_atlas.clone()
    }

    fn as_test(&mut self) -> Option<&mut TestWindow> {
        Some(self)
    }

    #[cfg(target_os = "windows")]
    fn get_raw_handle(&self) -> windows::Win32::Foundation::HWND {
        unimplemented!()
    }

    fn show_window_menu(&self, _position: Point<Pixels>) {
        unimplemented!()
    }

    fn start_window_move(&self) {
        unimplemented!()
    }

    fn update_ime_position(&self, _bounds: Bounds<Pixels>) {}

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        None
    }
}

pub(crate) struct TestAtlasState {
    next_id: u32,
    tiles: HashMap<AtlasKey, AtlasTile>,
}

pub(crate) struct TestAtlas(Mutex<TestAtlasState>);

impl TestAtlas {
    pub fn new() -> Self {
        TestAtlas(Mutex::new(TestAtlasState {
            next_id: 0,
            tiles: HashMap::default(),
        }))
    }
}

impl PlatformAtlas for TestAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: &crate::AtlasKey,
        build: &mut dyn FnMut() -> anyhow::Result<
            Option<(Size<crate::DevicePixels>, std::borrow::Cow<'a, [u8]>)>,
        >,
    ) -> anyhow::Result<Option<crate::AtlasTile>> {
        let mut state = self.0.lock();
        if let Some(tile) = state.tiles.get(key) {
            return Ok(Some(*tile));
        }
        drop(state);

        let Some((size, _)) = build()? else {
            return Ok(None);
        };

        let mut state = self.0.lock();
        state.next_id += 1;
        let texture_id = state.next_id;
        state.next_id += 1;
        let tile_id = state.next_id;

        state.tiles.insert(
            key.clone(),
            crate::AtlasTile {
                texture_id: AtlasTextureId {
                    index: texture_id,
                    kind: crate::AtlasTextureKind::Monochrome,
                },
                tile_id: TileId(tile_id),
                padding: 0,
                bounds: crate::Bounds {
                    origin: Point::default(),
                    size,
                },
            },
        );

        Ok(Some(state.tiles[key]))
    }

    fn remove(&self, key: &AtlasKey) {
        let mut state = self.0.lock();
        state.tiles.remove(key);
    }
}
