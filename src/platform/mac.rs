//! Macos screen have a y axis that goings up from the bottom of the screen and
//! an origin at the bottom left of the main display.
mod dispatcher;
mod display;
mod display_link;
mod events;
mod keyboard;

#[cfg(feature = "screen-capture")]
mod screen_capture;

#[cfg(not(feature = "macos-blade"))]
mod drawable_prefetch;
#[cfg(not(feature = "macos-blade"))]
mod metal_atlas;
#[cfg(not(feature = "macos-blade"))]
pub mod metal_renderer;

#[cfg(not(feature = "macos-blade"))]
use metal_renderer as renderer;
use objc2_core_foundation::CFRetained;
use objc2_core_video::CVImageBuffer;

#[cfg(feature = "macos-blade")]
use crate::platform::blade as renderer;

mod attributed_string;

#[cfg(feature = "font-kit")]
mod open_type;

#[cfg(feature = "font-kit")]
mod text_system;

mod accessibility;
mod platform;
mod window;
mod window_appearance;

use crate::{DevicePixels, Pixels, Size, px, size};
use objc2::{
    Encode, msg_send,
    rc::Retained,
    runtime::{AnyObject, Bool},
};
use objc2_foundation::{NSNotFound, NSRange, NSRect, NSSize, NSString, NSUInteger};
use std::{
    ffi::{CStr, c_char},
    ops::Range,
    ptr,
};

pub(crate) use dispatcher::*;
pub(crate) use display::*;
pub(crate) use display_link::*;
pub(crate) use keyboard::*;
pub(crate) use platform::*;
pub(crate) use window::*;

#[cfg(feature = "font-kit")]
pub(crate) use text_system::*;

/// A frame of video captured from a screen.
pub(crate) type PlatformScreenCaptureFrame = CFRetained<CVImageBuffer>;

pub(super) type Id = *mut AnyObject;
pub(super) const NIL: Id = ptr::null_mut();

pub(super) trait BoolExt {
    fn to_objc(self) -> Bool;
}

impl BoolExt for bool {
    fn to_objc(self) -> Bool {
        Bool::new(self)
    }
}

pub(super) trait NSStringExt {
    unsafe fn to_str(&self) -> &str;
}

impl NSStringExt for Id {
    unsafe fn to_str(&self) -> &str {
        unsafe {
            let cstr: *const c_char = msg_send![*self, UTF8String];
            if cstr.is_null() {
                ""
            } else {
                CStr::from_ptr(cstr).to_str().unwrap()
            }
        }
    }
}

pub(super) trait NSRangeExt {
    fn invalid() -> Self;
    fn is_valid(&self) -> bool;
    fn to_range(self) -> Option<Range<usize>>;
    fn from_range(range: Range<usize>) -> Self;
}

impl NSRangeExt for NSRange {
    fn invalid() -> Self {
        Self {
            location: NSNotFound as NSUInteger,
            length: 0,
        }
    }

    fn is_valid(&self) -> bool {
        self.location != NSNotFound as NSUInteger
    }

    fn to_range(self) -> Option<Range<usize>> {
        if self.is_valid() {
            let start = self.location;
            let end = start + self.length;
            Some(start..end)
        } else {
            None
        }
    }

    fn from_range(range: Range<usize>) -> Self {
        Self {
            location: range.start,
            length: range.len(),
        }
    }
}

pub(super) unsafe fn get_ivar<'a, T: Encode>(obj: &'a AnyObject, name: &CStr) -> &'a T {
    let ivar = obj.class().instance_variable(name).expect("ivar exists");
    unsafe { ivar.load(obj) }
}

pub(super) unsafe fn get_ivar_mut<'a, T: Encode>(obj: &'a mut AnyObject, name: &CStr) -> &'a mut T {
    let ivar = obj.class().instance_variable(name).expect("ivar exists");
    unsafe { ivar.load_mut(obj) }
}

pub(super) unsafe fn set_ivar<T: Encode>(obj: &AnyObject, name: &CStr, value: T) {
    let ivar = obj.class().instance_variable(name).expect("ivar exists");
    unsafe { ivar.load_ptr::<T>(obj).write(value) };
}

pub(super) fn ns_string(string: &str) -> Retained<NSString> {
    NSString::from_str(string)
}

impl From<NSSize> for Size<Pixels> {
    fn from(value: NSSize) -> Self {
        Size {
            width: px(value.width as f32),
            height: px(value.height as f32),
        }
    }
}

impl From<NSRect> for Size<Pixels> {
    fn from(rect: NSRect) -> Self {
        let NSSize { width, height } = rect.size;
        size(width.into(), height.into())
    }
}

impl From<NSRect> for Size<DevicePixels> {
    fn from(rect: NSRect) -> Self {
        let NSSize { width, height } = rect.size;
        size(DevicePixels(width as i32), DevicePixels(height as i32))
    }
}
