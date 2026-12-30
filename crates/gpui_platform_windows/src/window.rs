#![deny(unsafe_op_in_unsafe_fn)]

use std::{
    cell::{Cell, RefCell},
    num::NonZeroIsize,
    path::PathBuf,
    rc::{Rc, Weak},
    str::FromStr,
    sync::{Arc, Once, atomic::AtomicBool},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use futures::channel::oneshot::{self, Receiver};
use gpui_util::ResultExt;
use raw_window_handle as rwh;
use smallvec::SmallVec;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::Dwm::*,
        Graphics::Gdi::*,
        System::{
            Com::*, Diagnostics::Debug::MessageBeep, LibraryLoader::*, Memory::*, Ole::*,
            SystemServices::*,
        },
        UI::{Controls::*, HiDpi::*, Input::KeyboardAndMouse::*, Shell::*, WindowsAndMessaging::*},
    },
    core::*,
};

use crate::direct_manipulation::DirectManipulationHandler;
use crate::graphics::{GraphicsRenderer, GraphicsSession};
use crate::*;
use gpui::*;

pub(crate) struct WindowsWindow {
    pub(crate) inner: Rc<WindowsWindowInner>,
}

impl std::ops::Deref for WindowsWindow {
    type Target = WindowsWindowInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

pub(crate) struct WindowsWindowState {
    pub(crate) origin: Cell<Point<Pixels>>,
    pub(crate) logical_size: Cell<Size<Pixels>>,
    pub(crate) min_size: Option<Size<Pixels>>,
    fullscreen_restore_bounds: Cell<Bounds<Pixels>>,
    pub(crate) border_offset: WindowBorderOffset,
    pub(crate) window_theme: RefCell<Option<Owned<HTHEME>>>,
    pub(crate) appearance: Cell<WindowAppearance>,
    pub(crate) background_appearance: Cell<WindowBackgroundAppearance>,
    /// Whether the last key message was the keyboard repeating a held key (Arke:
    /// `Window::last_key_down_repeated`).
    pub(crate) last_key_down_repeated: Cell<bool>,
    /// Arke: whether the last key message was Alt let go, so that a character after it is one of
    /// the number pad's (Alt+0233).
    pub(crate) text_is_alt_code: Cell<bool>,
    pub(crate) scale_factor: Cell<f32>,
    pub(crate) restore_from_minimized: Cell<Option<Box<dyn FnMut(RequestFrameOptions)>>>,

    pub(crate) callbacks: Callbacks,
    pub(crate) frame_signal: Arc<PlatformFrameSignal>,
    pub(crate) fast_frame_request: Arc<crate::fast::frame_schedule::FrameRequest>,
    pub(crate) input_handler: Cell<Option<PlatformInputHandler>>,
    pub(crate) ime_enabled: Cell<bool>,
    pub(crate) pending_surrogate: Cell<Option<u16>>,
    pub(crate) last_reported_modifiers: Cell<Option<Modifiers>>,
    pub(crate) last_reported_capslock: Cell<Option<Capslock>>,
    pub(crate) hovered: Cell<bool>,
    pub(crate) mouse_tracking: Cell<bool>,
    pub(crate) last_visibility: Cell<Option<WindowVisibility>>,
    pub(crate) fast_teardown: crate::fast::teardown::Teardown,
    pub(crate) fast_resize_background: crate::fast::resize_background::ResizeBackground,
    pub(crate) direct_manipulation: DirectManipulationHandler,

    pub(crate) renderer: RefCell<GraphicsRenderer>,
    /// Set when the next `draw_window` call must be treated as a forced
    /// render. Used after a GPU device-lost recovery, where the next frame
    /// must both re-enable drawing (via `mark_drawable`) and bypass the GPUI
    /// view cache (which would otherwise replay stale atlas tile references
    /// from the previous frame),
    /// and when a forced render was requested while another draw was in
    /// progress and had to be deferred.
    pub(crate) force_render_pending: Cell<bool>,

    pub(crate) click_state: ClickState,
    pub(crate) current_cursor: Cell<Option<HCURSOR>>,
    /// Shared with [`WindowsPlatformState::cursor_visible`].
    pub(crate) cursor_visible: Arc<AtomicBool>,
    pub(crate) nc_button_pressed: Cell<Option<u32>>,

    pub(crate) display: Cell<WindowsDisplay>,
    /// Shared with [`WindowsPlatformState::draw_coordinator`] and every other window.
    pub(crate) draw_coordinator: Rc<DrawCoordinator>,
    fullscreen: Cell<Option<StyleAndBounds>>,
    pending_show: Cell<Option<SHOW_WINDOW_CMD>>,
    hwnd: HWND,
    pub(crate) a11y: RefCell<Option<A11yState>>,
    pub(crate) mouse_position: Cell<Point<Pixels>>,
    /// The `CF_HDROP` data of a drag that `start_external_drag` accepted, waiting for
    /// `WM_GPUI_START_EXTERNAL_DRAG` to start the OS drag outside of GPUI's update.
    pub(crate) pending_external_drag: RefCell<Option<Owned<HGLOBAL>>>,
}

pub(crate) struct WindowsWindowInner {
    pub(crate) hwnd: HWND,
    platform: Weak<WindowsPlatformInner>,
    pub(crate) destroyed: Cell<bool>,
    pub(crate) dialog_owner: Rc<crate::dialog::DialogOwner>,
    drop_target_helper: crate::fast::drop_target_helper::LazyDropTargetHelper,
    pub(crate) state: WindowsWindowState,
    system_settings: WindowsSystemSettings,
    pub(crate) handle: AnyWindowHandle,
    pub(crate) hide_title_bar: bool,
    pub(crate) is_movable: bool,
    pub(crate) is_resizable: bool,
    pub(crate) is_minimizable: bool,
    pub(crate) executor: ForegroundExecutor,
    pub(crate) validation_number: usize,
    pub(crate) main_receiver: PriorityQueueReceiver<RunnableVariant>,
    pub(crate) platform_window_handle: HWND,
    pub(crate) parent_hwnd: Option<HWND>,
    windows_build_number: u32,
    /// Arke: a `WindowKind::AnchoredPopup` (a menu level). It is owned by its parent window,
    /// never activated, and never takes focus.
    pub(crate) popup: bool,
    /// Arke: mouse input goes to the window below this popup (see `set_popup_mouse_passthrough`).
    pub(crate) mouse_passthrough: Cell<bool>,
    /// Arke: the part of this popup that takes the mouse, in client pixels; elsewhere it goes to
    /// the window below (see `set_popup_hit_area`). `None`: all of it.
    pub(crate) hit_area: Cell<Option<RECT>>,
}

impl WindowsWindowState {
    fn new(
        hwnd: HWND,
        graphics: &GraphicsSession,
        client_bounds: Bounds<DevicePixels>,
        restore_bounds: Bounds<DevicePixels>,
        fullscreen: Option<StyleAndBounds>,
        current_cursor: Option<HCURSOR>,
        cursor_visible: Arc<AtomicBool>,
        display: WindowsDisplay,
        min_size: Option<Size<Pixels>>,
        appearance: WindowAppearance,
        draw_coordinator: Rc<DrawCoordinator>,
        border_offset: WindowBorderOffset,
    ) -> Result<Self> {
        let scale_factor = {
            let monitor_dpi = unsafe { GetDpiForWindow(hwnd) } as f32;
            monitor_dpi / USER_DEFAULT_SCREEN_DPI as f32
        };
        let origin = logical_point(
            client_bounds.origin.x.0 as f32,
            client_bounds.origin.y.0 as f32,
            scale_factor,
        );
        let logical_size = client_bounds.size.to_pixels(scale_factor);
        let fullscreen_restore_bounds = Bounds {
            origin: logical_point(
                restore_bounds.origin.x.0 as f32,
                restore_bounds.origin.y.0 as f32,
                scale_factor,
            ),
            size: restore_bounds.size.to_pixels(scale_factor),
        };
        let restore_from_minimized = None;
        let font_params = system_font_rendering_params();
        #[cfg(feature = "d3d11")]
        let font_params = font_params.into();
        let mut renderer = graphics.create_renderer(hwnd, font_params)?;
        renderer.resize(client_bounds.size);
        let callbacks = Callbacks::default();
        let input_handler = None;
        let pending_surrogate = None;
        let last_reported_modifiers = None;
        let last_reported_capslock = None;
        let hovered = false;
        let click_state = ClickState::new();
        let nc_button_pressed = None;

        let fast_frame_request = crate::fast::frame_schedule::new_request(hwnd, &draw_coordinator);
        let direct_manipulation =
            DirectManipulationHandler::new(hwnd, scale_factor, Arc::clone(&fast_frame_request))
                .context("initializing Direct Manipulation")?;

        Ok(Self {
            origin: Cell::new(origin),
            logical_size: Cell::new(logical_size),
            fullscreen_restore_bounds: Cell::new(fullscreen_restore_bounds),
            border_offset,
            window_theme: RefCell::new(None),
            appearance: Cell::new(appearance),
            background_appearance: Cell::new(WindowBackgroundAppearance::Opaque),
            last_key_down_repeated: Cell::new(false),
            text_is_alt_code: Cell::new(false),
            scale_factor: Cell::new(scale_factor),
            restore_from_minimized: Cell::new(restore_from_minimized),
            min_size,
            callbacks,
            frame_signal: Arc::new(PlatformFrameSignal::new()),
            fast_frame_request,
            input_handler: Cell::new(input_handler),
            ime_enabled: Cell::new(true),
            pending_surrogate: Cell::new(pending_surrogate),
            last_reported_modifiers: Cell::new(last_reported_modifiers),
            last_reported_capslock: Cell::new(last_reported_capslock),
            hovered: Cell::new(hovered),
            mouse_tracking: Cell::new(false),
            last_visibility: Cell::new(None),
            fast_teardown: crate::fast::teardown::Teardown::default(),
            fast_resize_background: Default::default(),
            renderer: RefCell::new(renderer),
            force_render_pending: Cell::new(false),
            click_state,
            current_cursor: Cell::new(current_cursor),
            cursor_visible,
            nc_button_pressed: Cell::new(nc_button_pressed),
            display: Cell::new(display),
            fullscreen: Cell::new(fullscreen),
            pending_show: Cell::new(None),
            hwnd,
            draw_coordinator,
            direct_manipulation,
            a11y: RefCell::new(None),
            mouse_position: Cell::new(Point::default()),
            pending_external_drag: RefCell::new(None),
        })
    }

    #[inline]
    pub(crate) fn is_fullscreen(&self) -> bool {
        self.fullscreen.get().is_some()
    }

    pub(crate) fn is_maximized(&self) -> bool {
        !self.is_fullscreen() && unsafe { IsZoomed(self.hwnd) }.as_bool()
    }

    fn bounds(&self) -> Bounds<Pixels> {
        Bounds {
            origin: self.origin.get(),
            size: self.logical_size.get(),
        }
    }

    // Calculate the bounds used for saving and whether the window is maximized.
    fn calculate_window_bounds(&self) -> (Bounds<Pixels>, bool) {
        let placement = unsafe {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            crate::fast::teardown::window_placement(&self.fast_teardown, self.hwnd, &mut placement)
                .context("failed to get window placement")
                .log_err();
            placement
        };
        (
            calculate_client_rect(
                placement.rcNormalPosition,
                &self.border_offset,
                self.scale_factor.get(),
            ),
            placement.showCmd == SW_SHOWMAXIMIZED.0 as u32,
        )
    }

    fn window_bounds(&self) -> WindowBounds {
        let (bounds, maximized) = self.calculate_window_bounds();

        if self.is_fullscreen() {
            WindowBounds::Fullscreen(self.fullscreen_restore_bounds.get())
        } else if maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        }
    }

    /// get the logical size of the app's drawable area.
    ///
    /// Currently, GPUI uses the logical size of the app to handle mouse interactions (such as
    /// whether the mouse collides with other elements of GPUI).
    fn content_size(&self) -> Size<Pixels> {
        self.logical_size.get()
    }
}

impl WindowsWindowInner {
    pub(crate) fn unregister(&self) {
        if let Some(platform) = self.platform.upgrade() {
            platform.unregister_window(self.hwnd);
        }
    }

    /// Whether the window is being presented: shown and not minimized. Windows
    /// has no notification for a window fully covered by other windows, so
    /// that case reports `Visible`.
    pub(crate) fn visibility(&self) -> WindowVisibility {
        if is_window_presentable(self.hwnd) {
            WindowVisibility::Visible
        } else {
            WindowVisibility::Hidden
        }
    }

    fn new(context: &mut WindowCreateContext, hwnd: HWND) -> Result<Rc<Self>> {
        let state = WindowsWindowState::new(
            hwnd,
            &context.graphics,
            context.client_bounds,
            context.restore_bounds,
            context.fullscreen,
            context.current_cursor,
            context.cursor_visible.clone(),
            context.display,
            context.min_size,
            context.appearance,
            context.draw_coordinator.clone(),
            context.border_offset.clone(),
        )?;

        Ok(Rc::new(Self {
            hwnd,
            platform: context.platform.clone(),
            destroyed: Cell::new(false),
            dialog_owner: crate::dialog::DialogOwner::new(hwnd),
            drop_target_helper: context.drop_target_helper.clone(),
            state,
            handle: context.handle,
            hide_title_bar: context.hide_title_bar,
            is_movable: context.is_movable,
            is_resizable: context.is_resizable,
            is_minimizable: context.is_minimizable,
            executor: context.executor.clone(),
            validation_number: context.validation_number,
            main_receiver: context.main_receiver.clone(),
            platform_window_handle: context.platform_window_handle,
            system_settings: WindowsSystemSettings::new(),
            parent_hwnd: context.parent_hwnd,
            windows_build_number: context.windows_build_number,
            popup: context.popup,
            mouse_passthrough: Cell::new(false),
            hit_area: Cell::new(None),
        }))
    }

    fn toggle_fullscreen(self: &Rc<Self>) {
        let fast_task = {
            let this = self.clone();
            async move {
                let style = WINDOW_STYLE(get_window_long(this.hwnd, GWL_STYLE) as _);
                let (style, x, y, cx, cy) = match this.state.fullscreen.take() {
                    Some(windowed) => (
                        (style & !WINDOWED_STYLE) | windowed.style,
                        windowed.x,
                        windowed.y,
                        windowed.cx,
                        windowed.cy,
                    ),
                    None => {
                        let (window_bounds, _) = this.state.calculate_window_bounds();
                        this.state.fullscreen_restore_bounds.set(window_bounds);

                        let mut rc = RECT::default();
                        unsafe { GetWindowRect(this.hwnd, &mut rc) }
                            .context("failed to get window rect")
                            .log_err();
                        this.state.fullscreen.set(Some(StyleAndBounds {
                            style: style & WINDOWED_STYLE,
                            x: rc.left,
                            y: rc.top,
                            cx: rc.right - rc.left,
                            cy: rc.bottom - rc.top,
                        }));
                        let monitor = this.state.display.get().physical_bounds();
                        (
                            style & !FRAME_STYLE,
                            monitor.left().0,
                            monitor.top().0,
                            monitor.size.width.0,
                            monitor.size.height.0,
                        )
                    }
                };
                set_non_rude_hwnd(this.hwnd, !this.state.is_fullscreen());
                unsafe { set_window_long(this.hwnd, GWL_STYLE, style.0 as isize) };
                unsafe {
                    SetWindowPos(
                        this.hwnd,
                        None,
                        x,
                        y,
                        cx,
                        cy,
                        SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER,
                    )
                }
                .log_err();
            }
        };
        crate::fast::teardown::spawn_unless_destroyed(self, fast_task).detach();
    }

    fn show_initially(&self) {
        let Some(show) = self.state.pending_show.take() else {
            return;
        };
        if let Some(mut request_frame) = self.state.callbacks.request_frame.take() {
            request_frame(RequestFrameOptions {
                require_presentation: true,
                ..Default::default()
            });
            self.state.callbacks.request_frame.set(Some(request_frame));
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, show);
        }
    }

    pub(crate) fn system_settings(&self) -> &WindowsSystemSettings {
        &self.system_settings
    }
}

#[derive(Default)]
pub(crate) struct Callbacks {
    pub(crate) request_frame: Cell<Option<Box<dyn FnMut(RequestFrameOptions)>>>,
    pub(crate) input: Cell<Option<Box<dyn FnMut(PlatformInput) -> DispatchEventResult>>>,
    pub(crate) active_status_change: Cell<Option<Box<dyn FnMut(bool)>>>,
    pub(crate) visibility_change: Cell<Option<Box<dyn FnMut(WindowVisibility)>>>,
    pub(crate) hovered_status_change: Cell<Option<Box<dyn FnMut(bool)>>>,
    pub(crate) resize: Cell<Option<Box<dyn FnMut(Size<Pixels>, f32)>>>,
    pub(crate) moved: Cell<Option<Box<dyn FnMut()>>>,
    pub(crate) display_changed: Cell<Option<Box<dyn FnMut()>>>,
    pub(crate) should_close: Cell<Option<Box<dyn FnMut() -> bool>>>,
    pub(crate) close: Cell<Option<Box<dyn FnOnce()>>>,
    pub(crate) hit_test_window_control: Cell<Option<Box<dyn FnMut() -> Option<WindowControlArea>>>>,
    pub(crate) appearance_changed: Cell<Option<Box<dyn FnMut()>>>,
}

struct WindowCreateContext {
    inner: Option<Result<Rc<WindowsWindowInner>>>,
    handle: AnyWindowHandle,
    hide_title_bar: bool,
    display: WindowsDisplay,
    is_movable: bool,
    is_resizable: bool,
    is_minimizable: bool,
    min_size: Option<Size<Pixels>>,
    executor: ForegroundExecutor,
    current_cursor: Option<HCURSOR>,
    cursor_visible: Arc<AtomicBool>,
    drop_target_helper: crate::fast::drop_target_helper::LazyDropTargetHelper,
    validation_number: usize,
    main_receiver: PriorityQueueReceiver<RunnableVariant>,
    platform_window_handle: HWND,
    platform: Weak<WindowsPlatformInner>,
    appearance: WindowAppearance,
    windows_build_number: u32,
    graphics: GraphicsSession,
    draw_coordinator: Rc<DrawCoordinator>,
    parent_hwnd: Option<HWND>,
    /// Arke: this window is a `WindowKind::AnchoredPopup` (a menu level).
    popup: bool,
    border_offset: WindowBorderOffset,
    client_bounds: Bounds<DevicePixels>,
    restore_bounds: Bounds<DevicePixels>,
    fullscreen: Option<StyleAndBounds>,
}

impl WindowsWindow {
    pub(crate) fn new(
        handle: AnyWindowHandle,
        params: WindowParams,
        creation_info: WindowCreationInfo,
        // Arke: for a `WindowKind::AnchoredPopup`, the window of `PopupOptions::parent`.
        popup_owner: Option<HWND>,
    ) -> Result<Self> {
        // Arke: a popup is an owned, non-activating `WS_POPUP` placed at its anchor (see
        // `popup_rect`). Upstream rejects popups on Windows.
        let popup = match (&params.kind, popup_owner) {
            (WindowKind::AnchoredPopup(options), Some(owner)) => Some((
                owner,
                popup_rect(owner, options, params.window_bounds.get_bounds().size),
            )),
            (WindowKind::AnchoredPopup(_), None) => {
                return Err(popup::PopupNotSupportedError.into());
            }
            _ => None,
        };

        let WindowCreationInfo {
            icon,
            executor,
            current_cursor,
            cursor_visible,
            drop_target_helper,
            validation_number,
            main_receiver,
            platform_window_handle,
            platform,
            windows_build_number,
            graphics,
            draw_coordinator,
        } = creation_info;
        register_window_class(icon);
        let parent_hwnd = if params.kind == WindowKind::Dialog {
            let parent_window = unsafe { GetActiveWindow() };
            if parent_window.is_invalid() {
                None
            } else {
                // Disable the parent window to make this dialog modal
                unsafe {
                    EnableWindow(parent_window, false).as_bool();
                };
                Some(parent_window)
            }
        } else {
            None
        };
        let hide_title_bar = params
            .titlebar
            .as_ref()
            .map(|titlebar| titlebar.appears_transparent)
            .unwrap_or(true);
        let window_name = HSTRING::from(
            params
                .titlebar
                .as_ref()
                .and_then(|titlebar| titlebar.title.as_ref())
                .map(|title| title.as_ref())
                .unwrap_or(""),
        );

        let (mut dwexstyle, dwstyle) = if popup.is_some() {
            // Owned by its parent, so it stays above it without being topmost over other
            // programs; no taskbar button or Alt+Tab entry; never activated.
            (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, WS_POPUP)
        } else if params.kind == WindowKind::PopUp {
            (WS_EX_TOOLWINDOW | WS_EX_TOPMOST, WINDOW_STYLE(0x0))
        } else {
            let mut dwstyle = WS_SYSMENU;

            if params.is_resizable {
                dwstyle |= WS_THICKFRAME | WS_MAXIMIZEBOX;
            }

            if params.is_minimizable {
                dwstyle |= WS_MINIMIZEBOX;
            }
            let dwexstyle = if params.kind == WindowKind::Dialog {
                dwstyle |= WS_POPUP | WS_CAPTION;
                WS_EX_DLGMODALFRAME
            } else {
                WS_EX_APPWINDOW
            };

            (dwexstyle, dwstyle)
        };
        // A popup is all client area: no caption, so its window is exactly what is drawn in it
        // (a framed window would cut the panel's right and bottom by the frame).
        let framed = popup.is_none() && params.kind != WindowKind::PopUp;
        let dwstyle = if framed {
            dwstyle | WS_CAPTION | WS_CLIPSIBLINGS
        } else {
            dwstyle | WS_CLIPSIBLINGS
        };
        dwexstyle |= WS_EX_WINDOWEDGE;
        if graphics.uses_direct_composition() {
            dwexstyle |= WS_EX_NOREDIRECTIONBITMAP;
        }

        let hinstance = get_module_handle();
        // Arke: a popup is shown on the monitor it is placed on, so it starts with that monitor's
        // DPI.
        let popup_display = popup.map(|(_, rect)| {
            let corner = POINT {
                x: rect.left,
                y: rect.top,
            };
            let monitor = unsafe { MonitorFromPoint(corner, MONITOR_DEFAULTTONEAREST) };
            WindowsDisplay::display_id_for_monitor(monitor)
        });
        let display = if let Some(display_id) = popup_display.or(params.display_id) {
            WindowsDisplay::new(display_id)
        } else {
            None
        }
        .or_else(WindowsDisplay::primary_monitor)
        .context("failed to find any monitor")?;
        let appearance = system_appearance().unwrap_or_default();
        let popup_window = popup.is_some();
        // A popup is made at its place, so it gets that monitor's DPI from the start; a window is
        // made on the monitor it is meant for (see `initial_placement`).
        let popup_bounds = popup.map(|(_, rect)| Bounds {
            origin: point(DevicePixels(rect.left), DevicePixels(rect.top)),
            size: size(
                DevicePixels(rect.right - rect.left),
                DevicePixels(rect.bottom - rect.top),
            ),
        });
        let restore_bounds = popup_bounds
            .unwrap_or_else(|| restore_bounds(display, params.window_bounds.get_bounds()));
        let border_offset =
            WindowBorderOffset::new(dwstyle, dwexstyle, display.dpi(), hide_title_bar)?;
        let window_rect = popup
            .map(|(_, rect)| rect)
            .unwrap_or_else(|| calculate_window_rect(restore_bounds, &border_offset));
        let fullscreen =
            !popup_window && matches!(params.window_bounds, WindowBounds::Fullscreen(_));
        let monitor = display.physical_bounds();
        // What leaving fullscreen restores.
        let windowed = StyleAndBounds {
            style: dwstyle & WINDOWED_STYLE,
            x: window_rect.left,
            y: window_rect.top,
            cx: window_rect.right - window_rect.left,
            cy: window_rect.bottom - window_rect.top,
        };
        let created = if popup_window {
            StyleAndBounds {
                style: dwstyle,
                ..windowed
            }
        } else {
            match params.window_bounds {
                WindowBounds::Windowed(_) => StyleAndBounds {
                    style: dwstyle,
                    ..windowed
                },
                WindowBounds::Maximized(_) => StyleAndBounds {
                    style: dwstyle | WS_MAXIMIZE,
                    ..windowed
                },
                // `WS_POPUP` keeps Windows from adding `WS_CAPTION`.
                WindowBounds::Fullscreen(_) => StyleAndBounds {
                    style: (dwstyle & !FRAME_STYLE) | WS_POPUP,
                    x: monitor.left().0,
                    y: monitor.top().0,
                    cx: monitor.size.width.0,
                    cy: monitor.size.height.0,
                },
            }
        };
        let owner = popup.map(|(owner, _)| owner).or(parent_hwnd);
        let class_name = if popup_window {
            POPUP_CLASS_NAME
        } else {
            WINDOW_CLASS_NAME
        };
        let mut context = WindowCreateContext {
            inner: None,
            handle,
            hide_title_bar,
            display,
            is_movable: params.is_movable && !popup_window,
            is_resizable: params.is_resizable && !popup_window,
            is_minimizable: params.is_minimizable && !popup_window,
            min_size: params.window_min_size,
            executor,
            current_cursor,
            cursor_visible,
            drop_target_helper,
            validation_number,
            main_receiver,
            platform_window_handle,
            platform,
            appearance,
            windows_build_number,
            graphics,
            draw_coordinator,
            parent_hwnd,
            popup: popup_window,
            border_offset,
            client_bounds: if fullscreen { monitor } else { restore_bounds },
            restore_bounds,
            fullscreen: fullscreen.then_some(windowed),
        };
        let creation_result = unsafe {
            CreateWindowExW(
                dwexstyle,
                class_name,
                &window_name,
                created.style,
                created.x,
                created.y,
                created.cx,
                created.cy,
                owner,
                None,
                Some(hinstance.into()),
                Some(&context as *const _ as *const _),
            )
        };

        // Failure to create a `WindowsWindowState` can cause window creation to fail,
        // so check the inner result first.
        let this = context.inner.take().transpose()?;
        let hwnd = creation_result?;
        let this = this.unwrap();

        if popup_window {
            set_non_rude_hwnd(hwnd, true);
            configure_dwm_dark_mode(hwnd, appearance);
            hide_dwm_border(hwnd, windows_build_number);
            this.state
                .border_offset
                .update(hwnd, display.dpi(), hide_title_bar)?;
            // Popups take no drops: nothing was registered for teardown to revoke.
            crate::fast::teardown::no_drop_target(&this.state.fast_teardown);
            if params.show {
                // Returns whether it was visible before, not an error.
                let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            }
            return Ok(Self { inner: this });
        }

        register_drag_drop(&this)?;
        crate::fast::non_rude::set_on_create(hwnd, fullscreen);
        configure_dwm_dark_mode(hwnd, appearance);
        if params.kind == WindowKind::PopUp {
            hide_dwm_border(hwnd, windows_build_number);
        }
        // Both show the window in the state it was created in, while
        // `SW_SHOWNOACTIVATE` would restore a maximized window.
        let show = if params.show && !params.focus {
            SW_SHOWNA
        } else {
            SW_SHOW
        };
        this.state.pending_show.set(Some(show));

        if params.show {
            // Presenting the first frame and `ShowWindow` both need `App` to be
            // free, so show the window once the caller has returned.
            let window = this.clone();
            this.executor
                .spawn(async move { window.show_initially() })
                .detach();
        }

        Ok(Self { inner: this })
    }
}

impl rwh::HasWindowHandle for WindowsWindow {
    fn window_handle(&self) -> std::result::Result<rwh::WindowHandle<'_>, rwh::HandleError> {
        let raw = rwh::Win32WindowHandle::new(unsafe {
            NonZeroIsize::new_unchecked(self.inner.hwnd.0 as isize)
        })
        .into();
        Ok(unsafe { rwh::WindowHandle::borrow_raw(raw) })
    }
}

impl rwh::HasDisplayHandle for WindowsWindow {
    fn display_handle(&self) -> std::result::Result<rwh::DisplayHandle<'_>, rwh::HandleError> {
        Ok(rwh::DisplayHandle::windows())
    }
}

impl Drop for WindowsWindow {
    fn drop(&mut self) {
        if self.inner.destroyed.get() {
            return;
        }
        self.inner.unregister();
        // Hiding the HWND can report deactivation and visibility changes after
        // the GPUI window is gone.
        self.inner.state.callbacks.active_status_change.take();
        self.inner.state.callbacks.visibility_change.take();
        self.inner.state.callbacks.request_frame.take();
        crate::fast::teardown::clear_bounds_callbacks(&self.inner.state.callbacks);
        self.inner.dialog_owner.close();
        unsafe { ShowWindowAsync(self.inner.hwnd, SW_HIDE).ok().log_err() };
        // clone this `Rc` to prevent early release of the pointer
        let this = self.inner.clone();
        self.inner
            .executor
            .spawn(async move {
                this.dialog_owner.when_idle().await;
                if this.destroyed.get() {
                    return;
                }
                let handle = this.hwnd;
                unsafe {
                    crate::fast::teardown::revoke_drop_target(&this.state.fast_teardown, handle);
                    DestroyWindow(handle).log_err();
                }
            })
            .detach();
    }
}

impl PlatformWindow for WindowsWindow {
    fn bounds(&self) -> Bounds<Pixels> {
        self.state.bounds()
    }

    fn is_maximized(&self) -> bool {
        self.state.is_maximized()
    }

    fn window_bounds(&self) -> WindowBounds {
        self.state.window_bounds()
    }

    /// get the logical size of the app's drawable area.
    ///
    /// Currently, GPUI uses the logical size of the app to handle mouse interactions (such as
    /// whether the mouse collides with other elements of GPUI).
    fn content_size(&self) -> Size<Pixels> {
        self.state.content_size()
    }

    fn resize(&mut self, size: Size<Pixels>) {
        let hwnd = self.inner.hwnd;
        let bounds = gpui::bounds(self.bounds().origin, size).to_device_pixels(self.scale_factor());
        let rect = calculate_window_rect(bounds, &self.state.border_offset);

        self.inner
            .executor
            .spawn(async move {
                unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        bounds.origin.x.0,
                        bounds.origin.y.0,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        SWP_NOMOVE,
                    )
                    .context("unable to set window content size")
                    .log_err();
                }
            })
            .detach();
    }

    fn scale_factor(&self) -> f32 {
        self.state.scale_factor.get()
    }

    fn appearance(&self) -> WindowAppearance {
        self.state.appearance.get()
    }

    fn display(&self) -> Option<Rc<dyn PlatformDisplay>> {
        Some(Rc::new(self.state.display.get()))
    }

    fn mouse_position(&self) -> Point<Pixels> {
        let scale_factor = self.scale_factor();
        let point = unsafe {
            let mut point: POINT = std::mem::zeroed();
            GetCursorPos(&mut point)
                .context("unable to get cursor position")
                .log_err();
            crate::fast::teardown::to_client(
                &self.inner.state.fast_teardown,
                self.inner.hwnd,
                &mut point,
            );
            point
        };
        logical_point(point.x as f32, point.y as f32, scale_factor)
    }

    fn modifiers(&self) -> Modifiers {
        current_modifiers()
    }

    fn capslock(&self) -> Capslock {
        current_capslock()
    }

    fn set_input_handler(&mut self, input_handler: PlatformInputHandler) {
        self.state.input_handler.set(Some(input_handler));
    }

    fn take_input_handler(&mut self) -> Option<PlatformInputHandler> {
        self.state.input_handler.take()
    }

    fn prompt(
        &self,
        level: PromptLevel,
        msg: &str,
        detail: Option<&str>,
        answers: &[PromptButton],
    ) -> Option<Receiver<usize>> {
        let (mut done_tx, done_rx) = oneshot::channel();
        let msg = msg.to_string();
        let detail_string = detail.map(|detail| detail.to_string());
        let answers = answers.to_vec();
        let dialog = crate::dialog::show_dialog(
            Some(self.inner.dialog_owner.clone()),
            &self.inner.executor,
            move |handle| {
                unsafe {
                    let mut config = TASKDIALOGCONFIG::default();
                    config.cbSize = std::mem::size_of::<TASKDIALOGCONFIG>() as _;
                    config.hwndParent = handle;
                    config.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION;
                    let title;
                    let main_icon;
                    match level {
                        PromptLevel::Info => {
                            title = windows::core::w!("Info");
                            main_icon = TD_INFORMATION_ICON;
                        }
                        PromptLevel::Warning => {
                            title = windows::core::w!("Warning");
                            main_icon = TD_WARNING_ICON;
                        }
                        PromptLevel::Critical => {
                            title = windows::core::w!("Critical");
                            main_icon = TD_ERROR_ICON;
                        }
                    };
                    config.pszWindowTitle = title;
                    config.Anonymous1.pszMainIcon = main_icon;
                    let instruction = HSTRING::from(msg);
                    config.pszMainInstruction = PCWSTR::from_raw(instruction.as_ptr());
                    let hints_encoded;
                    if let Some(ref hints) = detail_string {
                        hints_encoded = HSTRING::from(hints);
                        config.pszContent = PCWSTR::from_raw(hints_encoded.as_ptr());
                    };
                    let mut button_id_map = Vec::with_capacity(answers.len());
                    let mut buttons = Vec::new();
                    let mut btn_encoded = Vec::new();
                    for (index, btn) in answers.iter().enumerate() {
                        let encoded = HSTRING::from(btn.label().as_ref());
                        let button_id = match btn {
                            PromptButton::Ok(_) => IDOK.0,
                            PromptButton::Cancel(_) => IDCANCEL.0,
                            // the first few low integer values are reserved for known buttons
                            // so for simplicity we just go backwards from -1
                            PromptButton::Other(_) => -(index as i32) - 1,
                        };
                        button_id_map.push(button_id);
                        buttons.push(TASKDIALOG_BUTTON {
                            nButtonID: button_id,
                            pszButtonText: PCWSTR::from_raw(encoded.as_ptr()),
                        });
                        btn_encoded.push(encoded);
                    }
                    config.cButtons = buttons.len() as _;
                    config.pButtons = buttons.as_ptr();

                    config.pfCallback = Some(crate::dialog::task_dialog_callback);
                    config.lpCallbackData = button_id_map.contains(&IDCANCEL.0) as isize;
                    let mut res = std::mem::zeroed();
                    TaskDialogIndirect(&config, Some(&mut res), None, None)
                        .context("unable to create task dialog")?;
                    Ok(button_id_map.iter().position(|&button_id| button_id == res))
                }
            },
        );
        self.inner
            .executor
            .spawn(async move {
                if let futures::future::Either::Left((result, _)) =
                    futures::future::select(dialog, done_tx.cancellation()).await
                    && let Some(Some(clicked)) = result
                        .context("native dialog thread stopped")
                        .and_then(|result| result)
                        .log_err()
                {
                    done_tx.send(clicked).ok();
                }
            })
            .detach();

        Some(done_rx)
    }

    fn activate(&self) {
        let hwnd = self.inner.hwnd;
        let this = self.inner.clone();
        self.inner
            .executor
            .spawn(async move {
                this.show_initially();

                unsafe {
                    // If the window is minimized, restore it.
                    if IsIconic(hwnd).as_bool() {
                        ShowWindowAsync(hwnd, SW_RESTORE).ok().log_err();
                    }

                    // Windows may deny activation. A launcher forwarding an open
                    // request can grant permission with AllowSetForegroundWindow.
                    let _ = SetForegroundWindow(hwnd);
                    let _ = BringWindowToTop(hwnd);
                    let _ = SetFocus(Some(hwnd));
                }
            })
            .detach();
    }

    fn request_attention(&self) {
        if self.is_active() {
            return;
        }

        let hwnd = self.inner.hwnd;
        self.inner
            .executor
            .spawn(async move {
                let info = FLASHWINFO {
                    cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
                    hwnd,
                    dwFlags: FLASHW_ALL,
                    uCount: 1,
                    dwTimeout: 0,
                };
                unsafe { FlashWindowEx(&info).ok().log_err() };
            })
            .detach();
    }

    fn is_active(&self) -> bool {
        self.inner.hwnd == unsafe { GetActiveWindow() }
    }

    fn visibility(&self) -> WindowVisibility {
        self.inner.visibility()
    }

    fn is_hovered(&self) -> bool {
        self.state.hovered.get()
    }

    fn background_appearance(&self) -> WindowBackgroundAppearance {
        self.state.background_appearance.get()
    }

    fn last_key_down_repeated(&self) -> bool {
        self.state.last_key_down_repeated.get()
    }

    fn text_is_alt_code(&self) -> bool {
        self.state.text_is_alt_code.get()
    }

    fn is_subpixel_rendering_supported(&self) -> bool {
        true
    }

    fn set_title(&mut self, title: &str) {
        unsafe { SetWindowTextW(self.inner.hwnd, &HSTRING::from(title)) }
            .inspect_err(|e| log::error!("Set title failed: {e}"))
            .ok();
    }

    fn set_background_appearance(&self, background_appearance: WindowBackgroundAppearance) {
        self.state.background_appearance.set(background_appearance);
        let hwnd = self.inner.hwnd;
        let build_number = self.inner.windows_build_number;

        // using Dwm APIs for Mica and MicaAlt backdrops.
        // others follow the set_window_composition_attribute approach
        match background_appearance {
            WindowBackgroundAppearance::Opaque => {
                set_window_composition_attribute(hwnd, build_number, None, 0);
                crate::fast::backdrop::clear(hwnd);
            }
            WindowBackgroundAppearance::Transparent => {
                set_window_composition_attribute(hwnd, build_number, None, 2);
                crate::fast::backdrop::clear(hwnd);
            }
            WindowBackgroundAppearance::Blurred => {
                crate::fast::backdrop::blur(hwnd, build_number);
            }
            WindowBackgroundAppearance::AcrylicBackdrop => {
                // Arke: the acrylic system backdrop, the same material `Blurred` uses on Windows
                // 11 (`DWMSBT_TRANSIENTWINDOW`), asked for by name.
                crate::fast::backdrop::blur(hwnd, build_number);
            }
            WindowBackgroundAppearance::MicaBackdrop => {
                // DWMSBT_MAINWINDOW => MicaBase
                dwm_set_window_composition_attribute(hwnd, build_number, 2);
            }
            WindowBackgroundAppearance::MicaAltBackdrop => {
                // DWMSBT_TABBEDWINDOW => MicaAlt
                dwm_set_window_composition_attribute(hwnd, build_number, 4);
            }
        }
    }

    fn minimize(&self) {
        if self.state.pending_show.get().is_some() {
            self.state.pending_show.set(Some(SW_SHOWMINNOACTIVE));
            return;
        }
        let hwnd = self.inner.hwnd;
        self.inner
            .executor
            .spawn(async move {
                unsafe { ShowWindowAsync(hwnd, SW_MINIMIZE).ok().log_err() };
            })
            .detach();
    }

    fn zoom(&self) {
        unsafe {
            if IsWindowVisible(self.inner.hwnd).as_bool() {
                ShowWindowAsync(self.inner.hwnd, SW_MAXIMIZE).ok().log_err();
            } else if self.state.pending_show.get().is_some() {
                // Windows can't maximize a hidden window without showing it,
                // so maximize it when it is first shown.
                self.state.pending_show.set(Some(SW_SHOWMAXIMIZED));
            }
        }
    }

    fn toggle_fullscreen(&self) {
        self.inner.toggle_fullscreen();
    }

    fn is_fullscreen(&self) -> bool {
        self.state.is_fullscreen()
    }

    fn frame_waker(&self) -> Option<Rc<dyn Fn()>> {
        crate::fast::frame_schedule::frame_waker(self)
    }

    fn schedule_frame(&self) {
        crate::fast::frame_schedule::schedule_frame(self)
    }

    fn on_request_frame(&self, callback: Box<dyn FnMut(RequestFrameOptions)>) {
        self.state.callbacks.request_frame.set(Some(callback));
    }

    fn on_input(&self, callback: Box<dyn FnMut(PlatformInput) -> DispatchEventResult>) {
        crate::fast::frame_schedule::on_input(self, callback)
    }

    fn on_active_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.inner
            .state
            .callbacks
            .active_status_change
            .set(Some(callback));
    }

    fn on_visibility_change(&self, callback: Box<dyn FnMut(WindowVisibility)>) {
        let callback = crate::fast::frame_schedule::on_visibility_change(self, callback);
        self.inner
            .state
            .last_visibility
            .set(Some(self.inner.visibility()));
        self.inner
            .state
            .callbacks
            .visibility_change
            .set(Some(callback));
    }

    fn on_hover_status_change(&self, callback: Box<dyn FnMut(bool)>) {
        self.inner
            .state
            .callbacks
            .hovered_status_change
            .set(Some(callback));
    }

    fn on_resize(&self, callback: Box<dyn FnMut(Size<Pixels>, f32)>) {
        self.state.callbacks.resize.set(Some(callback));
    }

    fn on_display_changed(&self, callback: Box<dyn FnMut()>) {
        self.state.callbacks.display_changed.set(Some(callback));
    }

    fn on_moved(&self, callback: Box<dyn FnMut()>) {
        self.state.callbacks.moved.set(Some(callback));
    }

    fn on_should_close(&self, callback: Box<dyn FnMut() -> bool>) {
        self.state.callbacks.should_close.set(Some(callback));
    }

    fn on_close(&self, callback: Box<dyn FnOnce()>) {
        self.state.callbacks.close.set(Some(callback));
    }

    fn on_hit_test_window_control(&self, callback: Box<dyn FnMut() -> Option<WindowControlArea>>) {
        self.inner
            .state
            .callbacks
            .hit_test_window_control
            .set(Some(callback));
    }

    fn on_appearance_changed(&self, callback: Box<dyn FnMut()>) {
        self.inner
            .state
            .callbacks
            .appearance_changed
            .set(Some(callback));
    }

    fn draw(&self, scene: &Scene) {
        crate::fast::teardown::draw(self, scene);
    }

    fn draw_composed(&self, scene: ComposedScene<'_>) {
        crate::fast::composition::draw_composed(self, scene);
        crate::fast::frame_schedule::schedule_frame(self);
    }

    fn enable_window_composition(&self) -> anyhow::Result<()> {
        crate::fast::composition::enable_window_composition(self)
    }

    fn create_native_surface(&self) -> anyhow::Result<Rc<dyn PlatformSurfaceAttachment>> {
        crate::fast::composition::create_native_surface(self)
    }

    fn set_composition_order(&self, surfaces: &[PlatformCompositionSurface]) -> anyhow::Result<()> {
        crate::fast::composition::set_composition_order(self, surfaces)
    }

    fn popup_host(&self) -> Option<&dyn gpui::PlatformPopupHost> {
        crate::fast::popup_host::host(self)
    }

    #[cfg(feature = "test-support")]
    fn render_to_image(&self, scene: &Scene) -> anyhow::Result<image::RgbaImage> {
        self.state
            .renderer
            .borrow_mut()
            .render_to_image(scene, self.state.background_appearance.get())
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.state.renderer.borrow().sprite_atlas()
    }

    fn get_raw_handle(&self) -> HWND {
        self.inner.hwnd
    }

    fn gpu_specs(&self) -> Option<GpuSpecs> {
        self.state.renderer.borrow().gpu_specs().log_err()
    }

    fn update_ime_position(&self, bounds: Bounds<Pixels>) {
        let scale_factor = self.state.scale_factor.get();
        let caret_position = POINT {
            x: (bounds.origin.x.as_f32() * scale_factor) as i32,
            y: (bounds.origin.y.as_f32() * scale_factor) as i32
                + ((bounds.size.height.as_f32() * scale_factor) as i32 / 2),
        };

        self.inner
            .update_ime_position(self.inner.hwnd, caret_position);
    }

    fn can_start_external_drag(&self) -> bool {
        true
    }

    fn start_external_drag(&self, payload: &ExternalDragPayload) -> bool {
        let ExternalDragPayload::Files(paths) = payload;
        // Encode the paths now so a payload with nothing draggable declines the drag
        // instead of handing GPUI's drag to an OS drag that never starts.
        let global = match drop_files_global(paths) {
            Ok(global) => global,
            Err(error) => {
                log::warn!("start_external_drag declined: {error:#}");
                return false;
            }
        };
        self.state.pending_external_drag.replace(Some(global));
        // SAFETY: `self.hwnd` is this window's handle, and the message carries no pointers.
        let posted = unsafe {
            PostMessageW(
                Some(self.hwnd),
                WM_GPUI_START_EXTERNAL_DRAG,
                WPARAM(self.validation_number),
                LPARAM(0),
            )
        }
        .log_err()
        .is_some();
        if !posted {
            self.state.pending_external_drag.take();
        }
        posted
    }

    fn play_system_bell(&self) {
        // MB_OK: The sound specified as the Windows Default Beep sound.
        let _ = unsafe { MessageBeep(MB_OK) };
    }

    fn a11y_init(&self, callbacks: gpui::A11yCallbacks) {
        let action_handler = A11yActionHandler(callbacks.action);
        let is_focused = unsafe { GetForegroundWindow() } == self.inner.hwnd;

        let adapter = accesskit_windows::Adapter::new(
            accesskit_windows::HWND(self.inner.hwnd.0),
            is_focused,
            action_handler,
        );

        let activation_handler = A11yActivationHandler {
            callback: callbacks.activation,
        };

        *self.state.a11y.borrow_mut() = Some(A11yState {
            adapter,
            activation_handler,
        });
    }

    fn a11y_tree_update(&self, tree_update: accesskit::TreeUpdate) {
        let events = {
            let mut a11y = self.state.a11y.borrow_mut();
            a11y.as_mut()
                .and_then(|a11y| a11y.adapter.update_if_active(|| tree_update))
        };
        // The borrow must be dropped before raising events, because
        // `events.raise()` calls `UiaRaiseAutomationPropertyChangedEvent`
        // which may send a nested `WM_GETOBJECT` back into this window
        // procedure, re-entering `handle_wm_getobject` which also borrows
        // `self.state.a11y`.
        if let Some(events) = events {
            events.raise();
        }
    }

    fn a11y_update_window_bounds(&self) {
        // Windows UIA handles window bounds tracking automatically.
    }
}

pub(crate) struct A11yState {
    pub(crate) adapter: accesskit_windows::Adapter,
    pub(crate) activation_handler: A11yActivationHandler,
}

pub(crate) struct A11yActivationHandler {
    callback: Box<dyn Fn() -> Option<accesskit::TreeUpdate> + Send + 'static>,
}

impl accesskit::ActivationHandler for A11yActivationHandler {
    fn request_initial_tree(&mut self) -> Option<accesskit::TreeUpdate> {
        (self.callback)()
    }
}

struct A11yActionHandler(Box<dyn Fn(accesskit::ActionRequest) + Send + 'static>);

impl accesskit::ActionHandler for A11yActionHandler {
    fn do_action(&mut self, request: accesskit::ActionRequest) {
        (self.0)(request);
    }
}

#[implement(IDropTarget)]
struct WindowsDragDropHandler(
    Rc<WindowsWindowInner>,
    /// The files as the source listed them when the drag entered.
    RefCell<SmallVec<[PathBuf; 2]>>,
    /// Arke: the keys last reported to GPUI from the drag's key state (`drop_effect.rs`).
    Cell<Option<Modifiers>>,
);

impl WindowsDragDropHandler {
    fn handle_drag_drop(&self, input: PlatformInput) {
        if let Some(mut func) = self.0.state.callbacks.input.take() {
            func(input);
            self.0.state.callbacks.input.set(Some(func));
        }
    }

    /// Arke: tells GPUI the keys held during the drag, when they changed. Another program has
    /// the keyboard while it drags, so the window hears them from nowhere else (#609).
    fn report_keys(&self, keys: MODIFIERKEYS_FLAGS) {
        let modifiers = crate::drop_effect::drag_modifiers(keys);
        if self.2.replace(Some(modifiers)) == Some(modifiers) {
            return;
        }
        let capslock = self
            .0
            .state
            .last_reported_capslock
            .get()
            .unwrap_or_else(current_capslock);
        self.handle_drag_drop(PlatformInput::ModifiersChanged(ModifiersChangedEvent {
            modifiers,
            capslock,
        }));
    }
}

/// The files a data object lists (`CF_HDROP`); else, when it describes virtual files, the marker
/// path of those; else, when it lists files but names none, the marker of a drop for the shell
/// to take (see `virtual_drop.rs`); else `None`.
pub(crate) unsafe fn dropped_paths(idata_obj: &IDataObject) -> Option<SmallVec<[PathBuf; 2]>> {
    let listed = unsafe { listed_paths(idata_obj) };
    let marker = |root: &str| SmallVec::from_elem(PathBuf::from(root), 1);
    match listed {
        Some(paths) if !paths.is_empty() => Some(paths),
        listed => {
            if crate::virtual_drop::offers_virtual_files(idata_obj) {
                Some(marker(crate::virtual_drop::VIRTUAL_DROP_ROOT))
            } else if listed.is_some() {
                Some(marker(crate::virtual_drop::SHELL_DROP_ROOT))
            } else {
                // Refused now, but made once the drop has returned (a browser's download): the
                // app asks for them in the background, as for virtual files.
                crate::virtual_drop::makes_files_later(idata_obj)
                    .then(|| marker(crate::virtual_drop::VIRTUAL_DROP_ROOT))
            }
        }
    }
}

/// The files a data object lists (`CF_HDROP`), or `None` if it lists none.
unsafe fn listed_paths(idata_obj: &IDataObject) -> Option<SmallVec<[PathBuf; 2]>> {
    let config = FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut() as _,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as _,
    };
    unsafe {
        if idata_obj.QueryGetData(&config as _) != S_OK
            && !crate::virtual_drop::lists_files(idata_obj)
        {
            return None;
        }
        // Arke: some sources (WeChat) say they have CF_HDROP while the drag passes over but only
        // hand it over on the drop (#482); that refusal isn't an error.
        let mut idata = match idata_obj.GetData(&config as _) {
            Ok(idata) => idata,
            Err(err) if err.code() == windows::Win32::Foundation::DV_E_FORMATETC => {
                log::debug!("drop source holds CF_HDROP back until the drop: {err}");
                return None;
            }
            Err(err) => {
                log::error!("reading the dropped files: {err}");
                return None;
            }
        };
        if idata.u.hGlobal.is_invalid() {
            return None;
        }
        let hdrop = HDROP(idata.u.hGlobal.0);
        let mut paths = SmallVec::<[PathBuf; 2]>::new();
        with_file_names(hdrop, |file_name| {
            if let Some(path) = PathBuf::from_str(&file_name).log_err() {
                paths.push(path);
            }
        });
        ReleaseStgMedium(&mut idata);
        Some(paths)
    }
}

#[allow(non_snake_case)]
impl IDropTarget_Impl for WindowsDragDropHandler_Impl {
    fn DragEnter(
        &self,
        pdataobj: windows::core::Ref<IDataObject>,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        unsafe {
            let idata_obj = pdataobj.ok()?;
            let cursor_position = POINT { x: pt.x, y: pt.y };
            if let Some(paths) = dropped_paths(idata_obj) {
                // Arke: what the source allows comes in; the effect a drop here would have goes
                // back, as the app answers with the keys held (`drop_effect.rs`, #609).
                let allowed = *pdweffect;
                *self.1.borrow_mut() = paths.clone();
                let mut cursor_position = cursor_position;
                ScreenToClient(self.0.hwnd, &mut cursor_position)
                    .ok()
                    .log_err();
                let scale_factor = self.0.state.scale_factor.get();
                let input = PlatformInput::FileDrop(FileDropEvent::Entered {
                    position: logical_point(
                        cursor_position.x as f32,
                        cursor_position.y as f32,
                        scale_factor,
                    ),
                    paths: ExternalPaths(paths),
                });
                self.2.set(None);
                self.report_keys(grfkeystate);
                // Arke: a right-button drag asks on the drop (#667).
                crate::drop_effect::note_button(grfkeystate);
                *pdweffect = crate::drop_effect::ask(allowed, || self.handle_drag_drop(input));
            } else {
                *pdweffect = DROPEFFECT_NONE;
                crate::virtual_drop::log_formats(idata_obj);
            }
            crate::fast::drop_target_helper::drag_enter(
                &self.0.drop_target_helper,
                self.0.hwnd,
                idata_obj,
                &cursor_position,
                *pdweffect,
            );
        }
        Ok(())
    }

    fn DragOver(
        &self,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let screen_position = POINT { x: pt.x, y: pt.y };
        let mut cursor_position = screen_position;
        unsafe {
            ScreenToClient(self.0.hwnd, &mut cursor_position)
                .ok()
                .log_err();
        }
        let scale_factor = self.0.state.scale_factor.get();
        let input = PlatformInput::FileDrop(FileDropEvent::Pending {
            position: logical_point(
                cursor_position.x as f32,
                cursor_position.y as f32,
                scale_factor,
            ),
        });
        // Arke: the keys first, then the move, whose handlers say what a drop would do
        // (`drop_effect.rs`, #609); the cursor shows that.
        self.report_keys(grfkeystate);
        crate::drop_effect::note_button(grfkeystate);
        unsafe {
            let allowed = *pdweffect;
            *pdweffect = crate::drop_effect::ask(allowed, || self.handle_drag_drop(input));
            crate::fast::drop_target_helper::drag_over(
                &self.0.drop_target_helper,
                &screen_position,
                *pdweffect,
            );
        }

        Ok(())
    }

    fn DragLeave(&self) -> windows::core::Result<()> {
        crate::fast::drop_target_helper::drag_leave(&self.0.drop_target_helper);
        let input = PlatformInput::FileDrop(FileDropEvent::Exited);
        self.handle_drag_drop(input);
        self.2.set(None);
        crate::drop_effect::drag_ended();

        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: windows::core::Ref<IDataObject>,
        grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> windows::core::Result<()> {
        let idata_obj = pdataobj.ok()?;
        let mut cursor_position = POINT { x: pt.x, y: pt.y };
        // Arke: what the source allows, for the app to keep to (`drop_effect.rs`).
        // SAFETY: OLE passes a valid pointer.
        let allowed = unsafe { *pdweffect };
        unsafe {
            // Arke: always reported as a copy, whatever Arke does: Arke moves the files itself,
            // and a source told "moved" may delete them.
            *pdweffect = DROPEFFECT_COPY;
            crate::fast::drop_target_helper::drop(
                &self.0.drop_target_helper,
                idata_obj,
                &cursor_position,
                *pdweffect,
            );
            ScreenToClient(self.0.hwnd, &mut cursor_position)
                .ok()
                .log_err();
        }
        let scale_factor = self.0.state.scale_factor.get();
        let position = logical_point(
            cursor_position.x as f32,
            cursor_position.y as f32,
            scale_factor,
        );
        // Ask for the files again: some sources only make them now. An archive manager (7-Zip,
        // NanaZip) lists placeholder paths while the drag is under way, extracts to a temp folder
        // when asked after the button is released, and deletes that folder once the drop
        // returns. When the list changed, the drag is entered again with it, so the drop sees
        // the real files (and can take them before this returns).
        // Arke: unless they aren't there yet and the drop can wait for them, asking in the
        // background (`drop_effect.rs`, #2596).
        let waits = crate::drop_effect::drop_may_wait()
            && self.1.borrow().iter().any(|path| !path.exists());
        if !waits
            && let Some(paths) = unsafe { dropped_paths(idata_obj) }
            && *self.1.borrow() != paths
        {
            *self.1.borrow_mut() = paths.clone();
            self.handle_drag_drop(PlatformInput::FileDrop(FileDropEvent::Exited));
            self.handle_drag_drop(PlatformInput::FileDrop(FileDropEvent::Entered {
                position,
                paths: ExternalPaths(paths),
            }));
        }
        crate::virtual_drop::log_drop(idata_obj, &self.1.borrow());
        // Arke: the keys held as the button was released decide what the drop does (#609).
        self.report_keys(grfkeystate);
        self.2.set(None);
        let input = PlatformInput::FileDrop(FileDropEvent::Submit { position });
        crate::drop_effect::dropping(allowed, || {
            let paths = self.1.borrow().clone();
            if waits
                || crate::virtual_drop::is_virtual_drop(&paths)
                || crate::virtual_drop::is_shell_drop(&paths)
            {
                // Virtual files, files to wait for, or a drop for the shell: the drop handler
                // takes the data object.
                crate::virtual_drop::offered_while(idata_obj, || self.handle_drag_drop(input));
            } else {
                self.handle_drag_drop(input);
            }
        });
        // Arke: the wait runs once the drop was handled, before it returns to its source, so the
        // source keeps the files and the app can handle its messages meanwhile.
        if let Some(wait) = crate::virtual_drop::take_wait() {
            wait();
        }

        Ok(())
    }
}

/// Runs the OS drag loop for `global`, the `CF_HDROP` data built by [`drop_files_global`].
pub(crate) fn start_file_drag(hwnd: HWND, global: Owned<HGLOBAL>) -> Result<DROPEFFECT> {
    // SAFETY: `hwnd` is the source window's handle. `format` and `medium` describe `global`,
    // a valid moveable global holding `CF_HDROP` data, and both outlive the `SetData` call.
    // With `fRelease` set, a successful `SetData` takes ownership of `global`, so it is
    // forgotten rather than freed; on failure `?` returns and `global` frees it. The data
    // object keeps the data alive for as long as drop targets can query it.
    unsafe {
        let data_object: IDataObject = SHCreateDataObject(None, None, None::<&IDataObject>)?;
        let format = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as _,
        };
        let medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as _,
            u: STGMEDIUM_0 { hGlobal: *global },
            pUnkForRelease: std::mem::ManuallyDrop::new(None),
        };
        data_object.SetData(&format, &medium, true)?;
        // `SetData` took ownership of the handle and frees it when the data object is released.
        // Dropping `global` would free it while drop targets can still read it.
        std::mem::forget(global);
        Ok(SHDoDragDrop(
            Some(hwnd),
            &data_object,
            None::<&IDropSource>,
            DROPEFFECT_COPY,
        )?)
    }
}

fn drop_files_global(paths: &FileDragPaths) -> Result<Owned<HGLOBAL>> {
    use std::os::windows::ffi::OsStrExt as _;

    let mut wide = Vec::<u16>::new();
    for (path, _) in paths.entries() {
        let start = wide.len();
        wide.extend(path.as_os_str().encode_wide());
        if wide[start..].contains(&0) {
            log::warn!("start_external_drag skipped path containing a nul character");
            wide.truncate(start);
            continue;
        }
        wide.push(0);
    }
    anyhow::ensure!(!wide.is_empty(), "no paths to drag");
    wide.push(0);

    let header_size = std::mem::size_of::<DROPFILES>();
    // SAFETY: The allocation holds the `DROPFILES` header followed by `wide`, and both writes
    // stay within it. `GlobalLock` returns memory aligned for any type, and the header size
    // keeps the path list `u16`-aligned. `global` frees the memory on the error path.
    unsafe {
        let global = Owned::new(GlobalAlloc(
            GMEM_MOVEABLE,
            header_size + std::mem::size_of_val(wide.as_slice()),
        )?);
        let ptr = GlobalLock(*global);
        anyhow::ensure!(!ptr.is_null(), "GlobalLock returned null");
        ptr.cast::<DROPFILES>().write(DROPFILES {
            pFiles: header_size as u32,
            pt: POINT::default(),
            fNC: false.into(),
            fWide: true.into(),
        });
        std::ptr::copy_nonoverlapping(
            wide.as_ptr(),
            ptr.cast::<u8>().add(header_size).cast::<u16>(),
            wide.len(),
        );
        GlobalUnlock(*global).ok();
        Ok(global)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ClickState {
    button: Cell<MouseButton>,
    last_click: Cell<Instant>,
    last_position: Cell<Point<DevicePixels>>,
    double_click_spatial_tolerance_width: Cell<i32>,
    double_click_spatial_tolerance_height: Cell<i32>,
    double_click_interval: Cell<Duration>,
    pub(crate) current_count: Cell<usize>,
}

impl ClickState {
    pub(crate) fn new() -> Self {
        let double_click_spatial_tolerance_width = unsafe { GetSystemMetrics(SM_CXDOUBLECLK) };
        let double_click_spatial_tolerance_height = unsafe { GetSystemMetrics(SM_CYDOUBLECLK) };
        let double_click_interval = Duration::from_millis(unsafe { GetDoubleClickTime() } as u64);

        ClickState {
            button: Cell::new(MouseButton::Left),
            last_click: Cell::new(Instant::now()),
            last_position: Cell::new(Point::default()),
            double_click_spatial_tolerance_width: Cell::new(double_click_spatial_tolerance_width),
            double_click_spatial_tolerance_height: Cell::new(double_click_spatial_tolerance_height),
            double_click_interval: Cell::new(double_click_interval),
            current_count: Cell::new(0),
        }
    }

    /// update self and return the needed click count
    pub(crate) fn update(&self, button: MouseButton, new_position: Point<DevicePixels>) -> usize {
        if self.button.get() == button && self.is_double_click(new_position) {
            self.current_count.update(|it| it + 1);
        } else {
            self.current_count.set(1);
        }
        self.last_click.set(Instant::now());
        self.last_position.set(new_position);
        self.button.set(button);

        self.current_count.get()
    }

    pub(crate) fn system_update(&self, wparam: usize) {
        match wparam {
            // SPI_SETDOUBLECLKWIDTH
            29 => self
                .double_click_spatial_tolerance_width
                .set(unsafe { GetSystemMetrics(SM_CXDOUBLECLK) }),
            // SPI_SETDOUBLECLKHEIGHT
            30 => self
                .double_click_spatial_tolerance_height
                .set(unsafe { GetSystemMetrics(SM_CYDOUBLECLK) }),
            // SPI_SETDOUBLECLICKTIME
            32 => self
                .double_click_interval
                .set(Duration::from_millis(unsafe { GetDoubleClickTime() } as u64)),
            _ => {}
        }
    }

    #[inline]
    fn is_double_click(&self, new_position: Point<DevicePixels>) -> bool {
        let diff = self.last_position.get() - new_position;

        self.last_click.get().elapsed() < self.double_click_interval.get()
            && diff.x.0.abs() <= self.double_click_spatial_tolerance_width.get()
            && diff.y.0.abs() <= self.double_click_spatial_tolerance_height.get()
    }
}

/// Removed from a window's style to make it fullscreen.
const FRAME_STYLE: WINDOW_STYLE = WINDOW_STYLE(
    WS_CAPTION.0 | WS_THICKFRAME.0 | WS_SYSMENU.0 | WS_MINIMIZEBOX.0 | WS_MAXIMIZEBOX.0,
);

/// Saved when a window becomes fullscreen and put back when it leaves.
const WINDOWED_STYLE: WINDOW_STYLE = WINDOW_STYLE(FRAME_STYLE.0 | WS_POPUP.0);

#[derive(Copy, Clone)]
struct StyleAndBounds {
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    cx: i32,
    cy: i32,
}

#[repr(C)]
struct WINDOWCOMPOSITIONATTRIBDATA {
    attrib: u32,
    pv_data: *mut std::ffi::c_void,
    cb_data: usize,
}

#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

type Color = (u8, u8, u8, u8);

#[derive(Debug, Default, Clone)]
pub(crate) struct WindowBorderOffset {
    pub(crate) width_offset: Cell<i32>,
    pub(crate) height_offset: Cell<i32>,
    /// Distance from the window rect's top-left corner to the client area's, in device pixels.
    /// The frame is not always split evenly: windows without a system title bar keep the client
    /// top at the window top (see `handle_calc_client_size`), so all of `height_offset` is below.
    pub(crate) left_offset: Cell<i32>,
    pub(crate) top_offset: Cell<i32>,
    caption_height: Cell<i32>,
}

impl WindowBorderOffset {
    pub(crate) fn new(
        style: WINDOW_STYLE,
        ex_style: WINDOW_EX_STYLE,
        dpi: u32,
        hide_title_bar: bool,
    ) -> anyhow::Result<Self> {
        let mut frame = RECT::default();
        unsafe { AdjustWindowRectExForDpi(&mut frame, style, false, ex_style, dpi)? };
        let top = if hide_title_bar { 0 } else { -frame.top };
        let this = Self::default();
        this.left_offset.set(-frame.left);
        this.top_offset.set(top);
        this.width_offset.set(frame.right - frame.left);
        this.height_offset.set(top + frame.bottom);
        this.caption_height.set(-frame.top);
        Ok(this)
    }

    /// Recomputes the frame from the window's current styles at `dpi`.
    pub(crate) fn update(&self, hwnd: HWND, dpi: u32, hide_title_bar: bool) -> anyhow::Result<()> {
        let style = WINDOW_STYLE(get_window_long(hwnd, GWL_STYLE) as _);
        let ex_style = WINDOW_EX_STYLE(get_window_long(hwnd, GWL_EXSTYLE) as _);
        let new = Self::new(style, ex_style, dpi, hide_title_bar)?;
        self.left_offset.set(new.left_offset.get());
        self.top_offset.set(new.top_offset.get());
        self.width_offset.set(new.width_offset.get());
        self.height_offset.set(new.height_offset.get());
        self.caption_height.set(new.caption_height.get());
        Ok(())
    }

    pub(crate) fn caption_height(&self) -> i32 {
        self.caption_height.get()
    }

    /// Frame thickness on the left, top, right and bottom, in device pixels.
    pub(crate) fn sides(&self) -> (i32, i32, i32, i32) {
        let (width, height) = (self.width_offset.get(), self.height_offset.get());
        let left = self.left_offset.get().clamp(0, width.max(0));
        let top = self.top_offset.get().clamp(0, height.max(0));
        (left, top, width - left, height - top)
    }
}

pub(crate) const WINDOW_CLASS_NAME: PCWSTR = crate::fast::class_names::WINDOW;
/// Arke: the class of `WindowKind::AnchoredPopup` windows (see `fast::class_names::POPUP`).
pub(crate) const POPUP_CLASS_NAME: PCWSTR = crate::fast::class_names::POPUP;

fn register_window_class(icon_handle: HICON) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for class in [WINDOW_CLASS_NAME, POPUP_CLASS_NAME] {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(window_procedure),
                hIcon: icon_handle,
                lpszClassName: PCWSTR(class.as_ptr()),
                style: CS_HREDRAW | CS_VREDRAW,
                hInstance: get_module_handle().into(),
                hbrBackground: unsafe { CreateSolidBrush(COLORREF(0x00000000)) },
                ..Default::default()
            };
            unsafe { RegisterClassW(&wc) };
        }
    });
}

unsafe extern "system" fn window_procedure(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let window_params = unsafe { &*(lparam.0 as *const CREATESTRUCTW) };
        let window_creation_context = window_params.lpCreateParams as *mut WindowCreateContext;
        let window_creation_context = unsafe { &mut *window_creation_context };
        return match WindowsWindowInner::new(window_creation_context, hwnd) {
            Ok(window_state) => {
                let weak = Box::new(Rc::downgrade(&window_state));
                unsafe { set_window_long(hwnd, GWLP_USERDATA, Box::into_raw(weak) as isize) };
                window_creation_context.inner = Some(Ok(window_state));
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
            Err(error) => {
                window_creation_context.inner = Some(Err(error));
                LRESULT(0)
            }
        };
    }

    // Arke: the integration API. It never touches the window state, which may be borrowed.
    if msg == WM_COPYDATA
        && let Some(answer) = unsafe { answer_copydata(hwnd, wparam, lparam) }
    {
        return answer;
    }

    // Arke: the app's cleanup for a window going away (see `set_destroy_handler`). It never
    // touches the window state either; the message then goes on as usual.
    if msg == WM_DESTROY
        && let Some(handler) = DESTROY_HANDLER.get()
    {
        handler(hwnd.0 as isize);
    }

    let ptr = get_window_long(hwnd, GWLP_USERDATA) as *mut Weak<WindowsWindowInner>;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    let inner = unsafe { &*ptr };
    let result = if let Some(inner) = inner.upgrade() {
        if msg == WM_NCDESTROY {
            inner.dialog_owner.close();
        }
        inner.handle_msg(hwnd, msg, wparam, lparam)
    } else {
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    };

    if msg == WM_NCDESTROY {
        unsafe { set_window_long(hwnd, GWLP_USERDATA, 0) };
        unsafe { drop(Box::from_raw(ptr)) };
    }

    result
}

pub(crate) fn window_from_hwnd(hwnd: HWND) -> Option<Rc<WindowsWindowInner>> {
    if hwnd.is_invalid() {
        return None;
    }

    let ptr = get_window_long(hwnd, GWLP_USERDATA) as *mut Weak<WindowsWindowInner>;
    if !ptr.is_null() {
        let inner = unsafe { &*ptr };
        inner.upgrade()
    } else {
        None
    }
}

/// Arke: the window of this thread under `hwnd` at `screen` (a `WM_NCHITTEST` point), if any:
/// whether Windows would pass a press it lets through (`HTTRANSPARENT`) on to another window.
pub(crate) fn thread_window_under(hwnd: HWND, screen: POINT) -> bool {
    unsafe {
        let under = WindowFromPoint(screen);
        if under.is_invalid() || under == hwnd {
            return false;
        }
        let mut our_pid = 0u32;
        let mut their_pid = 0u32;
        let our_thread = GetWindowThreadProcessId(hwnd, Some(&mut our_pid));
        let their_thread = GetWindowThreadProcessId(under, Some(&mut their_pid));
        our_thread != 0 && our_thread == their_thread
    }
}

/// Arke: lets mouse input through a popup (`WindowKind::AnchoredPopup`) to the window below it in
/// this thread, as while a closed menu fades out, or stops letting it through. `hwnd` is the
/// popup's window handle; other windows are left alone.
pub fn set_popup_mouse_passthrough(hwnd: isize, passthrough: bool) {
    if let Some(window) = window_from_hwnd(HWND(hwnd as _))
        && window.popup
    {
        window.mouse_passthrough.set(passthrough);
    }
}

/// Arke: where popup `hwnd` (`WindowKind::AnchoredPopup`) takes the mouse: `(left, top, right,
/// bottom)` in its client area's physical pixels, right and bottom exclusive. Elsewhere (the room
/// left around a menu's panel for its shadow) presses and moves go to the window below in this
/// thread, as if the popup weren't there. `None` makes all of it take the mouse again. Other
/// windows are left alone.
pub fn set_popup_hit_area(hwnd: isize, area: Option<(i32, i32, i32, i32)>) {
    if let Some(window) = window_from_hwnd(HWND(hwnd as _))
        && window.popup
    {
        window
            .hit_area
            .set(area.map(|(left, top, right, bottom)| RECT {
                left,
                top,
                right,
                bottom,
            }));
    }
}

thread_local! {
    /// Arke: an OLE drag started from inside GPUI's event dispatch is running on this thread.
    static IN_MODAL_DRAG: Cell<bool> = const { Cell::new(false) };
}

/// Arke: marks this thread as running Windows' modal drag loop (`DoDragDrop`) until the guard is
/// dropped. The loop is entered from inside GPUI's event dispatch, so the app is borrowed and
/// asking it where the window controls are can only fail: each `WM_NCHITTEST` (every mouse move
/// over the window) logged a "RefCell already borrowed" error (#338, #343). Meanwhile the hit
/// test answers without asking; nothing during a drag is a title bar or a caption button.
pub fn begin_modal_drag() -> ModalDragGuard {
    IN_MODAL_DRAG.with(|d| d.set(true));
    ModalDragGuard(())
}

/// Ends the modal drag mark when dropped (see [`begin_modal_drag`]).
#[must_use]
pub struct ModalDragGuard(());

impl Drop for ModalDragGuard {
    fn drop(&mut self) {
        IN_MODAL_DRAG.with(|d| d.set(false));
    }
}

/// Whether asking the app for a hit test now could only fail: in Windows' modal drag loop.
pub(crate) fn in_modal_drag() -> bool {
    IN_MODAL_DRAG.with(Cell::get)
}

/// Arke: `COPYDATASTRUCT::dwData` of the integration API's `WM_COPYDATA` messages ("ARKE"), both
/// requests and replies.
pub const COPYDATA_ID: usize = 0x454B_5241;

/// Answers a `WM_COPYDATA` request: the window it was sent to (HWND) and the request bytes, to the
/// reply bytes.
type CopyDataHandler = Box<dyn Fn(isize, &[u8]) -> Option<Vec<u8>> + Send + Sync>;

static COPYDATA_HANDLER: std::sync::OnceLock<CopyDataHandler> = std::sync::OnceLock::new();

/// How long a reply waits for the sender's window to take it.
const COPYDATA_REPLY_TIMEOUT_MS: u32 = 5000;

/// Arke: answers `WM_COPYDATA` messages tagged [`COPYDATA_ID`] sent to any of this process's
/// windows. `handler` gets the HWND the message was sent to and the request bytes, and returns
/// the reply bytes (`None`: not answered, the message gets the default handling). The reply goes
/// straight back to the sender's window (the message's `wParam`) as a `WM_COPYDATA` tagged
/// [`COPYDATA_ID`], before the message returns `TRUE`, as Total Commander does.
///
/// The handler runs inside the window procedure, on the UI thread, at any point GPUI lets Windows
/// deliver a sent message: it must not touch GPUI's app or entities. Only the first handler set
/// is kept.
pub fn set_copydata_handler(
    handler: impl Fn(isize, &[u8]) -> Option<Vec<u8>> + Send + Sync + 'static,
) {
    let _ = COPYDATA_HANDLER.set(Box::new(handler));
}

/// Runs as one of this process's windows is destroyed, with its HWND.
type DestroyHandler = Box<dyn Fn(isize) + Send + Sync>;

static DESTROY_HANDLER: std::sync::OnceLock<DestroyHandler> = std::sync::OnceLock::new();

/// Arke: `handler` runs with the HWND of each of this process's windows as it is destroyed
/// (`WM_DESTROY`), while the window still exists: what the app set on a window that Windows
/// keeps until it is taken off again (the taskbar's relaunch properties) is taken off there.
///
/// Like [`set_copydata_handler`]'s, the handler runs inside the window procedure, on the UI
/// thread: it must not touch GPUI's app or entities. Only the first handler set is kept.
pub fn set_destroy_handler(handler: impl Fn(isize) + Send + Sync + 'static) {
    let _ = DESTROY_HANDLER.set(Box::new(handler));
}

/// Arke: a `WM_COPYDATA` for [`set_copydata_handler`]; `None` leaves the message to the default
/// handling.
unsafe fn answer_copydata(hwnd: HWND, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
    use windows::Win32::System::DataExchange::COPYDATASTRUCT;
    let handler = COPYDATA_HANDLER.get()?;
    let data = lparam.0 as *const COPYDATASTRUCT;
    if data.is_null() {
        return None;
    }
    // SAFETY: for WM_COPYDATA, lParam points to a COPYDATASTRUCT valid during the message.
    let data = unsafe { &*data };
    if data.dwData != COPYDATA_ID {
        return None;
    }
    let request: &[u8] = if data.lpData.is_null() || data.cbData == 0 {
        &[]
    } else {
        // SAFETY: lpData holds cbData bytes, valid during the message.
        unsafe { std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize) }
    };
    let reply = handler(hwnd.0 as isize, request)?;
    let sender = HWND(wparam.0 as *mut _);
    let len = u32::try_from(reply.len()).ok();
    if let Some(len) = len
        && !sender.is_invalid()
        && sender != hwnd
        && unsafe { IsWindow(Some(sender)) }.as_bool()
    {
        let answer = COPYDATASTRUCT {
            dwData: COPYDATA_ID,
            cbData: len,
            lpData: reply.as_ptr() as *mut _,
        };
        // A timeout, so a sender that stopped answering can't hang this window.
        unsafe {
            SendMessageTimeoutW(
                sender,
                WM_COPYDATA,
                WPARAM(hwnd.0 as usize),
                LPARAM(&answer as *const COPYDATASTRUCT as isize),
                SMTO_ABORTIFHUNG | SMTO_BLOCK,
                COPYDATA_REPLY_TIMEOUT_MS,
                None,
            )
        };
    }
    Some(LRESULT(1))
}

fn get_module_handle() -> HMODULE {
    unsafe {
        let mut h_module = std::mem::zeroed();
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            windows::core::w!("ZedModule"),
            &mut h_module,
        )
        .expect("Unable to get module handle"); // this should never fail

        h_module
    }
}

fn register_drag_drop(window: &Rc<WindowsWindowInner>) -> Result<()> {
    let window_handle = window.hwnd;
    let handler = WindowsDragDropHandler(window.clone(), RefCell::default(), Cell::new(None));
    // The lifetime of `IDropTarget` is handled by Windows, it won't release until
    // we call `RevokeDragDrop`.
    // So, it's safe to drop it here.
    let drag_drop_handler: IDropTarget = handler.into();
    unsafe {
        RegisterDragDrop(window_handle, &drag_drop_handler)
            .context("unable to register drag-drop event")?;
    }
    Ok(())
}

fn calculate_window_rect(bounds: Bounds<DevicePixels>, border_offset: &WindowBorderOffset) -> RECT {
    // NOTE:
    // The reason we're not using `AdjustWindowRectEx()` here is
    // that the size reported by this function is incorrect.
    // You can test it, and there are similar discussions online.
    // See: https://stackoverflow.com/questions/12423584/how-to-set-exact-client-size-for-overlapped-window-winapi
    //
    // So we manually calculate these values here.
    let mut rect = RECT {
        left: bounds.left().0,
        top: bounds.top().0,
        right: bounds.right().0,
        bottom: bounds.bottom().0,
    };
    let (left_offset, top_offset, right_offset, bottom_offset) = border_offset.sides();
    rect.left -= left_offset;
    rect.top -= top_offset;
    rect.right += right_offset;
    rect.bottom += bottom_offset;
    rect
}

fn calculate_client_rect(
    rect: RECT,
    border_offset: &WindowBorderOffset,
    scale_factor: f32,
) -> Bounds<Pixels> {
    let (left_offset, top_offset, right_offset, bottom_offset) = border_offset.sides();
    let left = rect.left + left_offset;
    let top = rect.top + top_offset;
    let right = rect.right - right_offset;
    let bottom = rect.bottom - bottom_offset;
    let physical_size = size(DevicePixels(right - left), DevicePixels(bottom - top));
    Bounds {
        origin: logical_point(left as f32, top as f32, scale_factor),
        size: physical_size.to_pixels(scale_factor),
    }
}

/// The client bounds a new window restores to, in device pixels.
fn restore_bounds(display: WindowsDisplay, requested: Bounds<Pixels>) -> Bounds<DevicePixels> {
    // the bounds may be not inside the display
    let bounds = if display.check_given_bounds(requested) {
        requested
    } else {
        display.default_bounds()
    };
    // `bounds` is expressed in logical pixels for `display`, so it is converted
    // with that display's own scale factor, not the window's.
    bounds.to_device_pixels(display.scale_factor())
}

fn dwm_set_window_composition_attribute(hwnd: HWND, windows_build_number: u32, backdrop_type: u32) {
    // DWMWA_SYSTEMBACKDROP_TYPE is available only on version 22621 or later
    // using SetWindowCompositionAttributeType as a fallback
    if windows_build_number < 22621 {
        return;
    }

    unsafe {
        let result = DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &backdrop_type as *const _ as *const _,
            std::mem::size_of_val(&backdrop_type) as u32,
        );

        if !result.is_ok() {
            return;
        }
    }
}

/// Pop-ups are created as overlapped windows, which Windows 11 outlines with its window border
/// and rounds like any window. What they draw is a rounded panel of its own, with its shadow in
/// the room around it, so both are turned off: what is left is the panel, on nothing.
fn hide_dwm_border(hwnd: HWND, windows_build_number: u32) {
    // `DWMWA_BORDER_COLOR` and `DWMWA_WINDOW_CORNER_PREFERENCE` are available only on Windows 11
    // (build 22000) or later
    if windows_build_number < 22000 {
        return;
    }

    unsafe {
        let color = DWMWA_COLOR_NONE;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            &color as *const _ as *const _,
            std::mem::size_of_val(&color) as u32,
        )
        .log_err();
        let corners = DWMWCP_DONOTROUND;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corners as *const _ as *const _,
            std::mem::size_of_val(&corners) as u32,
        )
        .log_err();
    }
}

pub(crate) fn set_window_composition_attribute(
    hwnd: HWND,
    windows_build_number: u32,
    color: Option<Color>,
    state: u32,
) {
    if windows_build_number < 17763 {
        return;
    }

    unsafe {
        type SetWindowCompositionAttributeType =
            unsafe extern "system" fn(HWND, *mut WINDOWCOMPOSITIONATTRIBDATA) -> BOOL;
        let module_name = PCSTR::from_raw(c"user32.dll".as_ptr() as *const u8);
        if let Some(user32) = GetModuleHandleA(module_name)
            .context("Unable to get user32.dll handle")
            .log_err()
        {
            let func_name = PCSTR::from_raw(c"SetWindowCompositionAttribute".as_ptr() as *const u8);
            let Some(raw_set_window_composition_attribute) = GetProcAddress(user32, func_name)
            else {
                return;
            };
            let set_window_composition_attribute: SetWindowCompositionAttributeType =
                std::mem::transmute(raw_set_window_composition_attribute);
            let mut color = color.unwrap_or_default();
            let is_acrylic = state == 4;
            if is_acrylic && color.3 == 0 {
                color.3 = 1;
            }
            let accent = AccentPolicy {
                accent_state: state,
                accent_flags: if is_acrylic { 0 } else { 2 },
                gradient_color: (color.0 as u32)
                    | ((color.1 as u32) << 8)
                    | ((color.2 as u32) << 16)
                    | ((color.3 as u32) << 24),
                animation_id: 0,
            };
            let mut data = WINDOWCOMPOSITIONATTRIBDATA {
                attrib: 0x13,
                pv_data: &accent as *const _ as *mut _,
                cb_data: std::mem::size_of::<AccentPolicy>(),
            };
            let _ = set_window_composition_attribute(hwnd, &mut data as *mut _ as _);
        }
    }
}

/// Arke: where a `WindowKind::AnchoredPopup` goes, in physical screen pixels: its anchor is
/// `PopupOptions::anchor_rect` in the owner's client area (logical pixels), and its gravity
/// places `size` there.
fn popup_rect(owner: HWND, options: &popup::PopupOptions, size: Size<Pixels>) -> RECT {
    use popup::{PopupAnchor as A, PopupGravity as G};
    let owner_scale = unsafe { GetDpiForWindow(owner) } as f32 / USER_DEFAULT_SCREEN_DPI as f32;
    let mut origin = POINT::default();
    unsafe { ClientToScreen(owner, &mut origin).ok().log_err() };
    let rect = options.anchor_rect;
    let center = rect.center();
    let (ax, ay) = match options.anchor {
        A::Center => (center.x, center.y),
        A::Top => (center.x, rect.top()),
        A::Bottom => (center.x, rect.bottom()),
        A::Left => (rect.left(), center.y),
        A::Right => (rect.right(), center.y),
        A::TopLeft => (rect.left(), rect.top()),
        A::BottomLeft => (rect.left(), rect.bottom()),
        A::TopRight => (rect.right(), rect.top()),
        A::BottomRight => (rect.right(), rect.bottom()),
    };
    let x = origin.x + ((ax + options.offset.x).as_f32() * owner_scale).round() as i32;
    let y = origin.y + ((ay + options.offset.y).as_f32() * owner_scale).round() as i32;
    let monitor = unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST) };
    let (mut dpi_x, mut dpi_y) = (USER_DEFAULT_SCREEN_DPI, USER_DEFAULT_SCREEN_DPI);
    unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.log_err();
    let scale = dpi_x as f32 / USER_DEFAULT_SCREEN_DPI as f32;
    let width = (size.width.as_f32() * scale).round() as i32;
    let height = (size.height.as_f32() * scale).round() as i32;
    let (left, top) = match options.gravity {
        G::Center => (x - width / 2, y - height / 2),
        G::Top => (x - width / 2, y - height),
        G::Bottom => (x - width / 2, y),
        G::Left => (x - width, y - height / 2),
        G::Right => (x, y - height / 2),
        G::TopLeft => (x - width, y - height),
        G::BottomLeft => (x - width, y),
        G::TopRight => (x, y - height),
        G::BottomRight => (x, y),
    };
    RECT {
        left,
        top,
        right: left + width,
        bottom: top + height,
    }
}

// When the platform title bar is hidden, Windows may think that our application is meant to appear 'fullscreen'
// and will stop the taskbar from appearing on top of our window. Prevent this.
// https://devblogs.microsoft.com/oldnewthing/20250522-00/?p=111211
pub(crate) fn set_non_rude_hwnd(hwnd: HWND, non_rude: bool) {
    if non_rude {
        unsafe { SetPropW(hwnd, w!("NonRudeHWND"), Some(HANDLE(1 as _))) }.log_err();
    } else {
        crate::fast::non_rude::remove_prop(hwnd).log_err();
    }
}

/// Whether the window's contents can reach the screen: it's shown, not
/// minimized, and not cloaked by DWM, which hides windows on other virtual
/// desktops without changing their visible state.
pub(crate) fn is_window_presentable(hwnd: HWND) -> bool {
    unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() && !is_cloaked(hwnd) }
}

fn is_cloaked(hwnd: HWND) -> bool {
    let mut cloaked = 0u32;
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&raw mut cloaked).cast(),
            std::mem::size_of::<u32>() as u32,
        )
    }
    .is_ok_and(|()| cloaked != 0)
}

#[cfg(test)]
mod tests {
    use super::{
        ClickState, WindowBorderOffset, calculate_client_rect, calculate_window_rect,
        drop_files_global,
    };
    use gpui::{Bounds, DevicePixels, FileDragPaths, MouseButton, point, px, size};
    use std::{cell::Cell, path::PathBuf, time::Duration};
    use windows::Win32::UI::Shell::HDROP;

    fn border(width: i32, height: i32, left: i32, top: i32) -> WindowBorderOffset {
        WindowBorderOffset {
            width_offset: Cell::new(width),
            height_offset: Cell::new(height),
            left_offset: Cell::new(left),
            top_offset: Cell::new(top),
            caption_height: Cell::new(top),
        }
    }

    fn requested() -> Bounds<DevicePixels> {
        Bounds::new(
            point(DevicePixels(200), DevicePixels(150)),
            size(DevicePixels(360), DevicePixels(240)),
        )
    }

    #[test]
    fn test_frame_sides_follow_the_real_client_offset() {
        // System title bar: the caption is all above the client area.
        assert_eq!(border(16, 39, 8, 31).sides(), (8, 31, 8, 8));
        // Frameless: the client top stays at the window top, the whole frame height is below.
        assert_eq!(border(16, 8, 8, 0).sides(), (8, 0, 8, 8));
        // Offsets outside the frame are clamped instead of producing negative sides.
        assert_eq!(border(16, 8, 20, -3).sides(), (16, 0, 0, 8));
    }

    #[test]
    fn test_window_rect_keeps_the_requested_client_origin() {
        // (border, expected window rect as left, top, right, bottom)
        for (border, expected) in [
            (border(16, 39, 8, 31), (192, 119, 568, 398)),
            (border(16, 8, 8, 0), (192, 150, 568, 398)),
        ] {
            let rect = calculate_window_rect(requested(), &border);
            assert_eq!((rect.left, rect.top, rect.right, rect.bottom), expected);

            let client = calculate_client_rect(rect, &border, 1.0);
            assert_eq!(client.origin, point(px(200.), px(150.)));
            assert_eq!(client.size, size(px(360.), px(240.)));
        }
    }

    #[test]
    fn test_drop_files_global_round_trips_paths() {
        let paths = FileDragPaths::new([
            (PathBuf::from(r"C:\Users\Public\Documents"), true),
            (PathBuf::from(r"C:\Temp\naïve file.txt"), false),
            (PathBuf::from("C:\\Temp\\bad\0name"), false),
            (PathBuf::from(r"C:\Temp\after skipped.txt"), false),
        ]);
        let global = drop_files_global(&paths).unwrap();
        let mut names = Vec::new();
        crate::with_file_names(HDROP(global.0), |name| names.push(name));
        assert_eq!(
            names,
            [
                r"C:\Users\Public\Documents",
                r"C:\Temp\naïve file.txt",
                r"C:\Temp\after skipped.txt",
            ]
        );

        let only_invalid = FileDragPaths::new([(PathBuf::from("C:\\bad\0name"), false)]);
        assert!(drop_files_global(&only_invalid).is_err());
    }

    #[test]
    fn test_double_click_interval() {
        let state = ClickState::new();
        assert_eq!(
            state.update(MouseButton::Left, point(DevicePixels(0), DevicePixels(0))),
            1
        );
        assert_eq!(
            state.update(MouseButton::Right, point(DevicePixels(0), DevicePixels(0))),
            1
        );
        assert_eq!(
            state.update(MouseButton::Left, point(DevicePixels(0), DevicePixels(0))),
            1
        );
        assert_eq!(
            state.update(MouseButton::Left, point(DevicePixels(0), DevicePixels(0))),
            2
        );
        state
            .last_click
            .update(|it| it - Duration::from_millis(700));
        assert_eq!(
            state.update(MouseButton::Left, point(DevicePixels(0), DevicePixels(0))),
            1
        );
    }

    #[test]
    fn test_double_click_spatial_tolerance() {
        let state = ClickState::new();
        assert_eq!(
            state.update(MouseButton::Left, point(DevicePixels(-3), DevicePixels(0))),
            1
        );
        assert_eq!(
            state.update(MouseButton::Left, point(DevicePixels(0), DevicePixels(3))),
            2
        );
        assert_eq!(
            state.update(MouseButton::Right, point(DevicePixels(3), DevicePixels(2))),
            1
        );
        assert_eq!(
            state.update(MouseButton::Right, point(DevicePixels(10), DevicePixels(0))),
            1
        );
    }
}
