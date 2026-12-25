use std::ffi::{CStr, c_char, c_void};
use std::ptr;

type CFTypeRef = *const c_void;

const UTF8: u32 = 0x0800_0100;

/// Reads the bundle ID of the app in this folder, or returns `None` if it doesn't have one we
/// can read. Goes to disk, so don't ask for the same app in every scan.
pub fn bundle_id(app_folder: &str) -> Option<String> {
    // SAFETY: macOS reads `len` bytes of the text, and copies them.
    let url = Owned::new(unsafe {
        CFURLCreateFromFileSystemRepresentation(
            ptr::null(),
            app_folder.as_ptr(),
            app_folder.len() as isize,
            1,
        )
    })?;
    // SAFETY: `url` is a real URL, and stays around during the call.
    let info = Owned::new(unsafe { CFBundleCopyInfoDictionaryInDirectory(url.0) })?;

    // Any type can be in there, and 512 bytes is far more than an ID needs. If it doesn't fit,
    // there's no ID rather than half of one.
    let mut text = [0_u8; 512];
    // SAFETY: `id` belongs to `info`, which outlives it, and is only used as text once we know
    // that it is text. macOS writes at most `text.len()` bytes, ending with a zero.
    let copied = unsafe {
        let id = CFDictionaryGetValue(info.0, kCFBundleIdentifierKey);
        !id.is_null()
            && CFGetTypeID(id) == CFStringGetTypeID()
            && CFStringGetCString(id, text.as_mut_ptr().cast(), text.len() as isize, UTF8) != 0
    };
    if !copied {
        return None;
    }
    let id = CStr::from_bytes_until_nul(&text).ok()?.to_str().ok()?;
    Some(id.to_string())
}

/// Something macOS made for us, which we have to give back.
struct Owned(CFTypeRef);

impl Owned {
    fn new(object: CFTypeRef) -> Option<Self> {
        // Not `then_some`, which would make one from null and then release it.
        (!object.is_null()).then(|| Self(object))
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: it's not null, and we only give it back once.
        unsafe { CFRelease(self.0) };
    }
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBundleIdentifierKey: CFTypeRef;

    fn CFURLCreateFromFileSystemRepresentation(
        allocator: CFTypeRef,
        path: *const u8,
        len: isize,
        is_folder: u8,
    ) -> CFTypeRef;
    fn CFBundleCopyInfoDictionaryInDirectory(url: CFTypeRef) -> CFTypeRef;
    fn CFDictionaryGetValue(dictionary: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFGetTypeID(object: CFTypeRef) -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFStringGetCString(text: CFTypeRef, buffer: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFRelease(object: CFTypeRef);
}
