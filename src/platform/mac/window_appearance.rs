use super::Id;
use crate::WindowAppearance;
use objc2::msg_send;
use objc2_app_kit::{
    NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSAppearanceNameVibrantDark,
    NSAppearanceNameVibrantLight,
};
use objc2_foundation::NSString;

impl WindowAppearance {
    pub(crate) unsafe fn from_native(appearance: Id) -> Self {
        unsafe {
            let name: *const NSString = msg_send![appearance, name];
            let Some(name) = name.as_ref() else {
                return Self::Light;
            };
            if name == NSAppearanceNameVibrantLight {
                Self::VibrantLight
            } else if name == NSAppearanceNameVibrantDark {
                Self::VibrantDark
            } else if name == NSAppearanceNameAqua {
                Self::Light
            } else if name == NSAppearanceNameDarkAqua {
                Self::Dark
            } else {
                println!("unknown appearance: {name:?}");
                Self::Light
            }
        }
    }
}
