use super::Id;
use objc2::{class, msg_send};
use objc2_foundation::{NSRange, NSString, NSUInteger};

/// Helper trait for NSAttributedString operations used for rich clipboard writes.
#[allow(non_snake_case)]
pub trait NSAttributedString: Sized {
    unsafe fn alloc(_: Self) -> Id {
        unsafe { msg_send![class!(NSAttributedString), alloc] }
    }

    unsafe fn init_attributed_string(self, string: &NSString) -> Id;
    unsafe fn appendAttributedString_(self, attr_string: Id);
    unsafe fn RTFDFromRange_documentAttributes_(self, range: NSRange, attrs: Id) -> Id;
    unsafe fn RTFFromRange_documentAttributes_(self, range: NSRange, attrs: Id) -> Id;
    unsafe fn string(self) -> Id;
    unsafe fn length(self) -> NSUInteger;
}

impl NSAttributedString for Id {
    unsafe fn init_attributed_string(self, string: &NSString) -> Id {
        unsafe { msg_send![self, initWithString: string] }
    }

    unsafe fn appendAttributedString_(self, attr_string: Id) {
        unsafe {
            let _: () = msg_send![self, appendAttributedString: attr_string];
        }
    }

    unsafe fn RTFDFromRange_documentAttributes_(self, range: NSRange, attrs: Id) -> Id {
        unsafe { msg_send![self, RTFDFromRange: range, documentAttributes: attrs] }
    }

    unsafe fn RTFFromRange_documentAttributes_(self, range: NSRange, attrs: Id) -> Id {
        unsafe { msg_send![self, RTFFromRange: range, documentAttributes: attrs] }
    }

    unsafe fn string(self) -> Id {
        unsafe { msg_send![self, string] }
    }

    unsafe fn length(self) -> NSUInteger {
        unsafe { msg_send![self, length] }
    }
}

pub trait NSMutableAttributedString: NSAttributedString {
    unsafe fn alloc(_: Self) -> Id {
        unsafe { msg_send![class!(NSMutableAttributedString), alloc] }
    }
}

impl NSMutableAttributedString for Id {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::mac::NIL;
    use objc2_foundation::NSSize;

    #[test]
    #[ignore] // This was SIGSEGV-ing on CI but not locally; need to investigate https://github.com/zed-industries/zed/actions/runs/10362363230/job/28684225486?pr=15782#step:4:1348
    fn test_nsattributed_string() {
        #[allow(non_snake_case)]
        pub trait NSTextAttachment: Sized {
            unsafe fn alloc(_: Self) -> Id {
                unsafe { msg_send![class!(NSTextAttachment), alloc] }
            }
        }

        impl NSTextAttachment for Id {}

        unsafe {
            let image: Id = msg_send![class!(NSImage), alloc];
            let image_path = NSString::from_str("test.jpeg");
            let image: Id = msg_send![image, initWithContentsOfFile: &*image_path];
            let _size: NSSize = msg_send![image, size];

            let string = NSString::from_str("Test String");
            let attr_string = NSMutableAttributedString::alloc(NIL).init_attributed_string(&string);
            let hello_string = NSString::from_str("Hello World");
            let hello_attr_string =
                NSAttributedString::alloc(NIL).init_attributed_string(&hello_string);
            attr_string.appendAttributedString_(hello_attr_string);

            let attachment = NSTextAttachment::alloc(NIL);
            let _: () = msg_send![attachment, setImage: image];
            let image_attr_string: Id =
                msg_send![class!(NSAttributedString), attributedStringWithAttachment: attachment];
            attr_string.appendAttributedString_(image_attr_string);

            let another_string = NSString::from_str("Another String");
            let another_attr_string =
                NSAttributedString::alloc(NIL).init_attributed_string(&another_string);
            attr_string.appendAttributedString_(another_attr_string);

            let len = attr_string.length();

            let rtfd_data =
                attr_string.RTFDFromRange_documentAttributes_(NSRange::new(0, len), NIL);
            assert_ne!(rtfd_data, NIL);
        }
    }
}
