#![cfg(target_os = "windows")]

mod clipboard;
mod destination_list;
mod dialog;
mod direct_manipulation;
mod direct_write;
mod dispatcher;
mod display;
mod drop_effect;
mod events;
mod fast;
mod graphics;
mod keyboard;
mod platform;
mod system_notifications;
mod system_settings;
mod util;
mod virtual_drop;
mod vsync;
mod window;
mod wrapper;

pub(crate) use clipboard::*;
pub(crate) use destination_list::*;
pub(crate) use direct_write::*;
pub(crate) use dispatcher::*;
pub(crate) use display::*;
pub(crate) use events::*;
pub(crate) use keyboard::*;
pub(crate) use platform::*;
pub(crate) use system_notifications::*;
pub(crate) use system_settings::*;
pub(crate) use util::*;
pub(crate) use vsync::*;
pub(crate) use window::*;
pub(crate) use wrapper::*;

pub use platform::WindowsPlatform;

// Arke: the adapter windows render with, for textures other processes share (`gpui::SharedTexture`).
#[cfg(feature = "d3d11")]
pub use gpui_d3d11::adapter_luid;

// Arke: the keys and the effect of drags from other programs (see `drop_effect.rs`).
pub use drop_effect::{DropEffect, dragged_with_right_button, drop_allows, set_drop_effect};
// Arke: drops of virtual files (see `virtual_drop.rs`).
pub use virtual_drop::{
    SHELL_DROP_ROOT, VIRTUAL_DROP_ROOT, drop_paths, is_shell_drop, is_virtual_drop,
    take_dropped_data_object,
};
// Arke: Windows' modal drag loop runs inside event dispatch (see `begin_modal_drag`).
pub use window::{ModalDragGuard, begin_modal_drag};
// Arke: menus in popup windows and the integration API's `WM_COPYDATA` channel (see `window.rs`).
pub use window::{
    COPYDATA_ID, set_copydata_handler, set_destroy_handler, set_popup_hit_area,
    set_popup_mouse_passthrough,
};

pub(crate) use windows::Win32::Foundation::HWND;
