use super::{Id, NIL, NSStringExt, get_ivar, set_ivar};
use crate::{
    DevicePixels, ForegroundExecutor, SharedString, SourceMetadata,
    platform::{ScreenCaptureFrame, ScreenCaptureSource, ScreenCaptureStream},
    size,
};
use anyhow::{Result, anyhow};
use block2::RcBlock;
use collections::HashMap;
use core_graphics::display::{
    CGDirectDisplayID, CGDisplayCopyDisplayMode, CGDisplayModeGetPixelHeight,
    CGDisplayModeGetPixelWidth, CGDisplayModeRelease,
};
use ctor::ctor;
use futures::channel::oneshot;
use objc2::{
    class, msg_send,
    runtime::{AnyClass, AnyObject, Bool, ClassBuilder, Sel},
    sel,
};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSInteger, NSString, NSUInteger};
use std::{
    cell::RefCell,
    ffi::{CStr, c_void},
    mem, ptr,
    rc::Rc,
};

#[derive(Clone)]
pub struct MacScreenCaptureSource {
    sc_display: Id,
    meta: Option<ScreenMeta>,
}

pub struct MacScreenCaptureStream {
    sc_stream: Id,
    sc_stream_output: Id,
    meta: SourceMetadata,
}

static mut DELEGATE_CLASS: *const AnyClass = ptr::null();
static mut OUTPUT_CLASS: *const AnyClass = ptr::null();
const FRAME_CALLBACK_IVAR: &CStr = c"frame_callback";

#[allow(non_upper_case_globals)]
const SCStreamOutputTypeScreen: NSInteger = 0;

impl ScreenCaptureSource for MacScreenCaptureSource {
    fn metadata(&self) -> Result<SourceMetadata> {
        let (display_id, size) = unsafe {
            let display_id: CGDirectDisplayID = msg_send![self.sc_display, displayID];
            let display_mode_ref = CGDisplayCopyDisplayMode(display_id);
            let width = CGDisplayModeGetPixelWidth(display_mode_ref);
            let height = CGDisplayModeGetPixelHeight(display_mode_ref);
            CGDisplayModeRelease(display_mode_ref);

            (
                display_id,
                size(DevicePixels(width as i32), DevicePixels(height as i32)),
            )
        };
        let (label, is_main) = self
            .meta
            .clone()
            .map(|meta| (meta.label, meta.is_main))
            .unzip();

        Ok(SourceMetadata {
            id: display_id as u64,
            label,
            is_main,
            resolution: size,
        })
    }

    fn stream(
        &self,
        _foreground_executor: &ForegroundExecutor,
        frame_callback: Box<dyn Fn(ScreenCaptureFrame) + Send>,
    ) -> oneshot::Receiver<Result<Box<dyn ScreenCaptureStream>>> {
        unsafe {
            let stream: Id = msg_send![class!(SCStream), alloc];
            let filter: Id = msg_send![class!(SCContentFilter), alloc];
            let configuration: Id = msg_send![class!(SCStreamConfiguration), alloc];
            let delegate: Id = msg_send![DELEGATE_CLASS, alloc];
            let output: Id = msg_send![OUTPUT_CLASS, alloc];

            let excluded_windows: Id = msg_send![class!(NSArray), array];
            let filter: Id = msg_send![
                filter,
                initWithDisplay: self.sc_display,
                excludingWindows: excluded_windows
            ];
            let configuration: Id = msg_send![configuration, init];
            let _: () = msg_send![configuration, setScalesToFit: Bool::YES];
            let _: () = msg_send![configuration, setPixelFormat: 0x42475241u32];
            // let _: () = msg_send![configuration, setShowsCursor: Bool::NO];
            // let _: () = msg_send![configuration, setCaptureResolution: 3isize];
            let delegate: Id = msg_send![delegate, init];
            let output: Id = msg_send![output, init];

            set_ivar(
                output.as_ref().unwrap(),
                FRAME_CALLBACK_IVAR,
                Box::into_raw(Box::new(frame_callback)) as *mut c_void,
            );

            let meta = self.metadata().unwrap();
            let _: () = msg_send![configuration, setWidth: meta.resolution.width.0 as usize];
            let _: () = msg_send![configuration, setHeight: meta.resolution.height.0 as usize];
            let stream: Id = msg_send![
                stream,
                initWithFilter: filter,
                configuration: configuration,
                delegate: delegate
            ];
            let _: () = msg_send![filter, release];
            let _: () = msg_send![configuration, release];
            let _: () = msg_send![delegate, release];

            let (tx, rx) = oneshot::channel();

            let mut error: Id = NIL;
            let _: Bool = msg_send![
                stream,
                addStreamOutput: output,
                type: SCStreamOutputTypeScreen,
                sampleHandlerQueue: NIL,
                error: &mut error as *mut Id
            ];
            if error != NIL {
                let message: Id = msg_send![error, localizedDescription];
                let _: () = msg_send![stream, release];
                let _: () = msg_send![output, release];
                tx.send(Err(anyhow!("failed to add stream  output {message:?}")))
                    .ok();
                return rx;
            }

            let tx = Rc::new(RefCell::new(Some(tx)));
            let handler = RcBlock::new(move |error: Id| {
                let result = if error == NIL {
                    let stream = MacScreenCaptureStream {
                        meta: meta.clone(),
                        sc_stream: stream,
                        sc_stream_output: output,
                    };
                    Ok(Box::new(stream) as Box<dyn ScreenCaptureStream>)
                } else {
                    let message: Id = msg_send![error, localizedDescription];
                    let _: () = msg_send![stream, release];
                    let _: () = msg_send![output, release];
                    Err(anyhow!("failed to start screen capture stream {message:?}"))
                };
                if let Some(tx) = tx.borrow_mut().take() {
                    tx.send(result).ok();
                }
            });
            let _: () = msg_send![stream, startCaptureWithCompletionHandler: &*handler];
            rx
        }
    }
}

impl Drop for MacScreenCaptureSource {
    fn drop(&mut self) {
        unsafe {
            let _: () = msg_send![self.sc_display, release];
        }
    }
}

impl ScreenCaptureStream for MacScreenCaptureStream {
    fn metadata(&self) -> Result<SourceMetadata> {
        Ok(self.meta.clone())
    }
}

impl Drop for MacScreenCaptureStream {
    fn drop(&mut self) {
        unsafe {
            let mut error: Id = NIL;
            let _: Bool = msg_send![
                self.sc_stream,
                removeStreamOutput: self.sc_stream_output,
                type: SCStreamOutputTypeScreen,
                error: &mut error as *mut Id
            ];
            if error != NIL {
                let message: Id = msg_send![error, localizedDescription];
                log::error!("failed to add stream  output {message:?}");
            }

            let handler = RcBlock::new(move |error: Id| {
                if error != NIL {
                    let message: Id = msg_send![error, localizedDescription];
                    log::error!("failed to stop screen capture stream {message:?}");
                }
            });
            let _: () = msg_send![self.sc_stream, stopCaptureWithCompletionHandler: &*handler];
            let _: () = msg_send![self.sc_stream, release];
            let _: () = msg_send![self.sc_stream_output, release];
        }
    }
}

#[derive(Clone)]
struct ScreenMeta {
    label: SharedString,
    // Is this the screen with menu bar?
    is_main: bool,
}

unsafe fn screen_id_to_human_label() -> HashMap<CGDirectDisplayID, ScreenMeta> {
    unsafe {
        let screens: Id = msg_send![class!(NSScreen), screens];
        let count: usize = msg_send![screens, count];
        let mut map = HashMap::default();
        let screen_number_key = NSString::from_str("NSScreenNumber");
        for i in 0..count {
            let screen: Id = msg_send![screens, objectAtIndex: i];
            let device_desc: Id = msg_send![screen, deviceDescription];
            if device_desc == NIL {
                continue;
            }

            let nsnumber: Id = msg_send![device_desc, objectForKey: &*screen_number_key];
            if nsnumber == NIL {
                continue;
            }

            let screen_id: u32 = msg_send![nsnumber, unsignedIntValue];

            let name: Id = msg_send![screen, localizedName];
            if name != NIL {
                let cstr: *const std::os::raw::c_char = msg_send![name, UTF8String];
                let rust_str = std::ffi::CStr::from_ptr(cstr)
                    .to_string_lossy()
                    .into_owned();
                map.insert(
                    screen_id,
                    ScreenMeta {
                        label: rust_str.into(),
                        is_main: i == 0,
                    },
                );
            }
        }
        map
    }
}

pub(crate) fn get_sources() -> oneshot::Receiver<Result<Vec<Rc<dyn ScreenCaptureSource>>>> {
    unsafe {
        let (tx, rx) = oneshot::channel();
        let tx = Rc::new(RefCell::new(Some(tx)));
        let screen_id_to_label = screen_id_to_human_label();
        let block = RcBlock::new(move |shareable_content: Id, error: Id| {
            let Some(tx) = tx.borrow_mut().take() else {
                return;
            };

            let result = if error == NIL {
                let displays: Id = msg_send![shareable_content, displays];
                let count: NSUInteger = msg_send![displays, count];
                let mut result = Vec::new();
                for i in 0..count {
                    let display: Id = msg_send![displays, objectAtIndex: i];
                    let id: CGDirectDisplayID = msg_send![display, displayID];
                    let meta = screen_id_to_label.get(&id).cloned();
                    let source = MacScreenCaptureSource {
                        sc_display: msg_send![display, retain],
                        meta,
                    };
                    result.push(Rc::new(source) as Rc<dyn ScreenCaptureSource>);
                }
                Ok(result)
            } else {
                let msg: Id = msg_send![error, localizedDescription];
                Err(anyhow!(
                    "Screen share failed: {:?}",
                    NSStringExt::to_str(&msg)
                ))
            };
            tx.send(result).ok();
        });

        let _: () = msg_send![
            class!(SCShareableContent),
            getShareableContentExcludingDesktopWindows: Bool::YES,
            onScreenWindowsOnly: Bool::YES,
            completionHandler: &*block
        ];
        rx
    }
}

#[ctor]
unsafe fn build_classes() {
    let mut decl = ClassBuilder::new(c"GPUIStreamDelegate", class!(NSObject)).unwrap();
    unsafe {
        decl.add_method(
            sel!(outputVideoEffectDidStartForStream:),
            output_video_effect_did_start_for_stream as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(outputVideoEffectDidStopForStream:),
            output_video_effect_did_stop_for_stream as extern "C" fn(&'static AnyObject, Sel, Id),
        );
        decl.add_method(
            sel!(stream:didStopWithError:),
            stream_did_stop_with_error as extern "C" fn(&'static AnyObject, Sel, Id, Id),
        );
        DELEGATE_CLASS = decl.register();

        let mut decl = ClassBuilder::new(c"GPUIStreamOutput", class!(NSObject)).unwrap();
        decl.add_method(
            sel!(stream:didOutputSampleBuffer:ofType:),
            stream_did_output_sample_buffer_of_type
                as extern "C" fn(&'static AnyObject, Sel, Id, Id, NSInteger),
        );
        decl.add_ivar::<*mut c_void>(FRAME_CALLBACK_IVAR);

        OUTPUT_CLASS = decl.register();
    }
}

extern "C" fn output_video_effect_did_start_for_stream(_this: &AnyObject, _: Sel, _stream: Id) {}

extern "C" fn output_video_effect_did_stop_for_stream(_this: &AnyObject, _: Sel, _stream: Id) {}

extern "C" fn stream_did_stop_with_error(_this: &AnyObject, _: Sel, _stream: Id, _error: Id) {}

extern "C" fn stream_did_output_sample_buffer_of_type(
    this: &AnyObject,
    _: Sel,
    _stream: Id,
    sample_buffer: Id,
    buffer_type: NSInteger,
) {
    if buffer_type != SCStreamOutputTypeScreen {
        return;
    }

    unsafe {
        let Some(sample_buffer) = (sample_buffer as *const CMSampleBuffer).as_ref() else {
            return;
        };
        if let Some(buffer) = sample_buffer.image_buffer() {
            let callback: Box<Box<dyn Fn(ScreenCaptureFrame)>> =
                Box::from_raw(*get_ivar::<*mut c_void>(this, FRAME_CALLBACK_IVAR) as *mut _);
            callback(ScreenCaptureFrame(buffer));
            mem::forget(callback);
        }
    }
}
