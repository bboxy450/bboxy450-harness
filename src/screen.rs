// Copyright 2026 Boxy (bboxy450) and contributors.
// SPDX-License-Identifier: LicenseRef-bboxy450-Software-License-1.0-Draft
// Project: bboxy450-harness — https://github.com/bboxy450/bboxy450-harness
// License: https://github.com/bboxy450/bboxy450-harness/blob/main/LICENSE
// Credit copied/adapted/translated reuse accurately; independent inspiration credit requested.
// Policy: https://github.com/bboxy450/bboxy450-harness/blob/main/ATTRIBUTION.md
//! `bboxy450-harness screen`: this machine's own screen as an RFB 3.8 server
//! (RFC 6143) on stdin and stdout. `desktop.local()` in the Python SDK starts it
//! and speaks to it with the client it already uses for remote desktops, so a
//! local screen is one more target and no port is opened.
//!
//! Inspired by OpenAI's Codex Computer Use helper (read as strings and imports
//! only): one process that holds the OS permissions captures the screen and posts
//! the input, and the agent never touches the OS itself. No code or text copied.
//! The protocol is written from RFC 6143.

use std::io::{self, Read, Write};
use std::sync::mpsc;
use std::time::Duration;

/// What the server needs from a screen. Pixels are rows of R, G, B, unused.
pub trait Screen {
    fn size(&self) -> (u16, u16);
    fn frame(&mut self) -> Result<Vec<u8>, String>;
    /// RFB button mask: 1 left, 2 middle, 4 right, 8/16 wheel up/down, 32/64 left/right.
    fn pointer(&mut self, x: u16, y: u16, buttons: u8);
    /// An X11 keysym, pressed or released.
    fn key(&mut self, keysym: u32, down: bool);
    /// True once the person at the machine has taken the screen back.
    fn stopped(&self) -> bool {
        false
    }
}

/// A screen with no OS behind it, for tests: a press of the left button paints a
/// white 4x4 block there, and a key press writes its keysym into the first pixel.
pub struct Fake {
    width: u16,
    height: u16,
    pixels: Vec<u8>,
}
impl Fake {
    pub fn new(width: u16, height: u16) -> Self {
        let mut pixels = Vec::with_capacity(width as usize * height as usize * 4);
        for _ in 0..width as usize * height as usize {
            pixels.extend_from_slice(&[16, 32, 48, 0]);
        }
        Self {
            width,
            height,
            pixels,
        }
    }
}
impl Screen for Fake {
    fn size(&self) -> (u16, u16) {
        (self.width, self.height)
    }
    fn frame(&mut self) -> Result<Vec<u8>, String> {
        Ok(self.pixels.clone())
    }
    fn pointer(&mut self, x: u16, y: u16, buttons: u8) {
        if buttons & 1 == 0 {
            return;
        }
        for row in y..(y + 4).min(self.height) {
            for column in x..(x + 4).min(self.width) {
                let at = (row as usize * self.width as usize + column as usize) * 4;
                self.pixels[at..at + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
    }
    fn key(&mut self, keysym: u32, down: bool) {
        if down {
            self.pixels[..3].copy_from_slice(&[keysym as u8, (keysym >> 8) as u8, 1]);
        }
    }
}

enum Message {
    Update { incremental: bool },
    Key { keysym: u32, down: bool },
    Pointer { x: u16, y: u16, buttons: u8 },
    Closed,
}

fn exact(input: &mut impl Read, count: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; count];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Client messages after the handshake; anything RFB 3.8 does not define ends the link.
fn read_messages(mut input: impl Read, messages: mpsc::Sender<Message>) {
    let mut next = || -> io::Result<Option<Message>> {
        let kind = exact(&mut input, 1)?[0];
        Ok(match kind {
            // SetPixelFormat: the one format served is the one our client asks for.
            0 => {
                exact(&mut input, 19)?;
                None
            }
            2 => {
                let head = exact(&mut input, 3)?;
                exact(
                    &mut input,
                    4 * u16::from_be_bytes([head[1], head[2]]) as usize,
                )?;
                None
            }
            3 => Some(Message::Update {
                incremental: exact(&mut input, 9)?[0] != 0,
            }),
            4 => {
                let body = exact(&mut input, 7)?;
                Some(Message::Key {
                    down: body[0] != 0,
                    keysym: u32::from_be_bytes([body[3], body[4], body[5], body[6]]),
                })
            }
            5 => {
                let body = exact(&mut input, 5)?;
                Some(Message::Pointer {
                    buttons: body[0],
                    x: u16::from_be_bytes([body[1], body[2]]),
                    y: u16::from_be_bytes([body[3], body[4]]),
                })
            }
            6 => {
                let head = exact(&mut input, 7)?;
                let length = u32::from_be_bytes([head[3], head[4], head[5], head[6]]);
                io::copy(&mut (&mut input).take(length as u64), &mut io::sink())?;
                None
            }
            _ => return Err(io::ErrorKind::InvalidData.into()),
        })
    };
    loop {
        match next() {
            Ok(Some(message)) => {
                if messages.send(message).is_err() {
                    return;
                }
            }
            Ok(None) => {}
            Err(_) => {
                let _ = messages.send(Message::Closed);
                return;
            }
        }
    }
}

fn send_frame(output: &mut impl Write, size: (u16, u16), pixels: &[u8]) -> io::Result<()> {
    let mut head = vec![0, 0, 0, 1, 0, 0, 0, 0];
    head.extend_from_slice(&size.0.to_be_bytes());
    head.extend_from_slice(&size.1.to_be_bytes());
    head.extend_from_slice(&0i32.to_be_bytes());
    output.write_all(&head)?;
    output.write_all(pixels)?;
    output.flush()
}

/// Serve one client until it leaves. `refusal` ends the handshake with its text
/// as the RFB reason, which the client shows as the error.
pub fn serve(
    screen: Result<Box<dyn Screen>, String>,
    mut input: impl Read + Send + 'static,
    mut output: impl Write,
    title: &str,
) -> io::Result<()> {
    output.write_all(b"RFB 003.008\n")?;
    output.flush()?;
    exact(&mut input, 12)?;
    let mut screen = match screen {
        Ok(screen) => screen,
        Err(reason) => {
            output.write_all(&[0])?;
            output.write_all(&(reason.len() as u32).to_be_bytes())?;
            output.write_all(reason.as_bytes())?;
            return output.flush();
        }
    };
    output.write_all(&[1, 1])?; // one security type: None. The parent process is the lock.
    output.flush()?;
    exact(&mut input, 1)?;
    output.write_all(&0u32.to_be_bytes())?;
    output.flush()?;
    exact(&mut input, 1)?;
    let size = screen.size();
    let mut init = Vec::new();
    init.extend_from_slice(&size.0.to_be_bytes());
    init.extend_from_slice(&size.1.to_be_bytes());
    // 32 bits a pixel, depth 24, little-endian, true colour, red in the low byte.
    init.extend_from_slice(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 0, 8, 16, 0, 0, 0]);
    init.extend_from_slice(&(title.len() as u32).to_be_bytes());
    init.extend_from_slice(title.as_bytes());
    output.write_all(&init)?;
    output.flush()?;

    let (sender, messages) = mpsc::channel();
    std::thread::spawn(move || read_messages(input, sender));
    let (mut sent, mut waiting): (Option<Vec<u8>>, bool) = (None, false);
    loop {
        match messages.recv_timeout(Duration::from_millis(150)) {
            Ok(Message::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Ok(Message::Key { keysym, down }) => screen.key(keysym, down),
            Ok(Message::Pointer { x, y, buttons }) => {
                screen.pointer(x.min(size.0 - 1), y.min(size.1 - 1), buttons)
            }
            Ok(Message::Update { incremental: true }) => waiting = true,
            Ok(Message::Update { incremental: false }) => {
                let pixels = screen.frame().map_err(io::Error::other)?;
                send_frame(&mut output, size, &pixels)?;
                (sent, waiting) = (Some(pixels), false);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        // The person's Stop outranks the client: the link closes, nothing is queued.
        if screen.stopped() {
            return Ok(());
        }
        // An incremental request is answered when the screen differs from what
        // the client last received, and not before.
        if waiting {
            let pixels = screen.frame().map_err(io::Error::other)?;
            if sent.as_ref() != Some(&pixels) {
                send_frame(&mut output, size, &pixels)?;
                (sent, waiting) = (Some(pixels), false);
            }
        }
    }
}

/// `bboxy450-harness screen [--fake WIDTHxHEIGHT | --app NAME]`.
pub fn main(mut arguments: impl Iterator<Item = String>) -> i32 {
    let screen: Result<Box<dyn Screen>, String> = match arguments.next().as_deref() {
        Some("--fake") => match arguments
            .next()
            .and_then(|size| {
                let (w, h) = size.split_once('x')?;
                Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?))
            })
            .filter(|(w, h)| *w > 0 && *h > 0)
        {
            Some((width, height)) => Ok(Box::new(Fake::new(width, height))),
            None => {
                eprintln!("bboxy450-harness screen --fake WIDTHxHEIGHT");
                return 2;
            }
        },
        None => local(None),
        Some("--app") => match arguments.next() {
            Some(app) if !app.is_empty() => local(Some(&app)),
            _ => {
                eprintln!("bboxy450-harness screen --app NAME");
                return 2;
            }
        },
        Some(_) => {
            eprintln!(
                "bboxy450-harness screen [--fake WIDTHxHEIGHT | --app NAME]: this screen, or one app's front window, as RFB on stdin and stdout"
            );
            return 2;
        }
    };
    match serve(screen, io::stdin(), io::stdout().lock(), "this machine") {
        Ok(()) => 0,
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(error) => {
            eprintln!("bboxy450-harness screen: {error}");
            1
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn local(_app: Option<&str>) -> Result<Box<dyn Screen>, String> {
    Err("desktop_local_unsupported: this machine's own screen is served on macOS only; use desktop.up(host) for an X display".into())
}

/// What a button change does to one app. A single left click there is first
/// an Accessibility press of the control under it, and the release of a press
/// is already spent; everything else, and a press that found nothing, is posted.
#[derive(Debug, PartialEq)]
enum Click {
    Press,
    Spent,
    Post,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn click(one_app: bool, bit: u8, down: bool, clicks: i64, pressed: bool) -> Click {
    match (one_app && bit == 1 && clicks == 1, down, pressed) {
        (true, true, _) => Click::Press,
        (true, false, true) => Click::Spent,
        _ => Click::Post,
    }
}

#[cfg(target_os = "macos")]
fn local(app: Option<&str>) -> Result<Box<dyn Screen>, String> {
    mac::Mac::open(app).map(|screen| Box::new(screen) as Box<dyn Screen>)
}

#[cfg(target_os = "macos")]
mod mac {
    //! The main display through public CoreGraphics calls, declared here so the
    //! harness links no extra crate. The framebuffer is in points, the unit input
    //! events use, so a pixel of a shot is the coordinate of a click.
    //!
    //! With an app named, the screen is that app's front window, captured by
    //! window id whether covered or not, and input is posted to the app's process:
    //! the person's pointer and focus stay theirs. Inspired by OpenAI's Codex
    //! Computer Use helper, which names the same route (`postToPid`, capture by
    //! window id) in its symbols; no code or text copied.
    //!
    //! The person's own Esc stops the server: a listen-only event tap sees every
    //! key press, and the events posted here carry a mark that tells them apart.
    use super::Screen;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;

    /// Set by the event tap when the person presses Esc.
    static STOPPED: AtomicBool = AtomicBool::new(false);
    /// kCGEventSourceUserData on every event this server posts.
    const MARK: i64 = 0x6262_6f78;
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Point {
        x: f64,
        y: f64,
    }
    type Ref = *const c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGMainDisplayID() -> u32;
        fn CGDisplayPixelsWide(display: u32) -> usize;
        fn CGDisplayPixelsHigh(display: u32) -> usize;
        fn CGDisplayCreateImage(display: u32) -> Ref;
        fn CGImageGetWidth(image: Ref) -> usize;
        fn CGImageGetHeight(image: Ref) -> usize;
        fn CGImageGetBytesPerRow(image: Ref) -> usize;
        fn CGImageGetBitsPerPixel(image: Ref) -> usize;
        fn CGImageGetBitmapInfo(image: Ref) -> u32;
        fn CGImageGetDataProvider(image: Ref) -> Ref;
        fn CGDataProviderCopyData(provider: Ref) -> Ref;
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
        fn CGPreflightPostEventAccess() -> bool;
        fn CGRequestPostEventAccess() -> bool;
        fn CGEventCreateMouseEvent(source: Ref, kind: u32, at: Point, button: u32) -> Ref;
        fn CGEventCreateKeyboardEvent(source: Ref, key: u16, down: bool) -> Ref;
        fn CGEventCreateScrollWheelEvent2(
            source: Ref,
            units: u32,
            wheels: u32,
            vertical: i32,
            horizontal: i32,
            depth: i32,
        ) -> Ref;
        fn CGEventKeyboardSetUnicodeString(event: Ref, length: usize, text: *const u16);
        fn CGEventSetIntegerValueField(event: Ref, field: u32, value: i64);
        fn CGEventSetFlags(event: Ref, flags: u64);
        fn CGEventPost(tap: u32, event: Ref);
        fn CGEventPostToPid(pid: i32, event: Ref);
        fn CGEventGetIntegerValueField(event: Ref, field: u32) -> i64;
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            mask: u64,
            callback: extern "C" fn(Ref, u32, Ref, *mut c_void) -> Ref,
            info: *mut c_void,
        ) -> Ref;
        fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> Ref;
        fn CGWindowListCreateImage(bounds: Rect, list: u32, window: u32, image: u32) -> Ref;
        fn CGRectMakeWithDictionaryRepresentation(dictionary: Ref, rect: *mut Rect) -> bool;
        #[allow(non_upper_case_globals)]
        static kCGWindowOwnerName: Ref;
        #[allow(non_upper_case_globals)]
        static kCGWindowOwnerPID: Ref;
        #[allow(non_upper_case_globals)]
        static kCGWindowNumber: Ref;
        #[allow(non_upper_case_globals)]
        static kCGWindowBounds: Ref;
        #[allow(non_upper_case_globals)]
        static kCGWindowLayer: Ref;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDataGetBytePtr(data: Ref) -> *const u8;
        fn CFDataGetLength(data: Ref) -> isize;
        fn CFRelease(object: Ref);
        fn CFArrayGetCount(array: Ref) -> isize;
        fn CFArrayGetValueAtIndex(array: Ref, index: isize) -> Ref;
        fn CFDictionaryGetValue(dictionary: Ref, key: Ref) -> Ref;
        fn CFNumberGetValue(number: Ref, kind: isize, value: *mut c_void) -> bool;
        fn CFStringGetCString(string: Ref, buffer: *mut u8, size: isize, encoding: u32) -> bool;
        fn CFMachPortCreateRunLoopSource(allocator: Ref, port: Ref, order: isize) -> Ref;
        fn CFRunLoopGetCurrent() -> Ref;
        fn CFRunLoopAddSource(run_loop: Ref, source: Ref, mode: Ref);
        fn CFRunLoopRun();
        fn CFStringCreateWithCString(
            allocator: Ref,
            text: *const std::ffi::c_char,
            encoding: u32,
        ) -> Ref;
        fn CFEqual(left: Ref, right: Ref) -> bool;
        #[allow(non_upper_case_globals)]
        static kCFRunLoopCommonModes: Ref;
    }
    #[link(name = "ApplicationServices", kind = "framework")]
    unsafe extern "C" {
        fn AXUIElementCreateApplication(pid: i32) -> Ref;
        fn AXUIElementCopyElementAtPosition(app: Ref, x: f32, y: f32, element: *mut Ref) -> i32;
        fn AXUIElementCopyActionNames(element: Ref, names: *mut Ref) -> i32;
        fn AXUIElementCopyAttributeValue(element: Ref, attribute: Ref, value: *mut Ref) -> i32;
        fn AXUIElementPerformAction(element: Ref, action: Ref) -> i32;
    }

    /// Presses the control under `at` in the app `pid`, as Accessibility does for
    /// a person who cannot use a pointer: the element there, or the nearest
    /// container of it that can be pressed. A click posted to a process carries no
    /// window, and AppKit and SwiftUI views drop it; a press needs none. False when
    /// nothing there can be pressed, a gap between buttons for one.
    fn press(pid: i32, at: Point) -> bool {
        // SAFETY: every object below is created or copied here, checked for null,
        // and released once; the strings are NUL-terminated literals.
        unsafe {
            let name = |text: &[u8]| {
                CFStringCreateWithCString(std::ptr::null(), text.as_ptr().cast(), 0x0800_0100)
            };
            let (action, parent) = (name(b"AXPress\0"), name(b"AXParent\0"));
            let app = AXUIElementCreateApplication(pid);
            let mut element: Ref = std::ptr::null();
            let mut pressed = false;
            if !app.is_null()
                && AXUIElementCopyElementAtPosition(app, at.x as f32, at.y as f32, &mut element)
                    == 0
            {
                // The label inside a button is hit first; the window is far above.
                for _ in 0..4 {
                    if element.is_null() {
                        break;
                    }
                    let mut names: Ref = std::ptr::null();
                    let can = AXUIElementCopyActionNames(element, &mut names) == 0
                        && !names.is_null()
                        && (0..CFArrayGetCount(names))
                            .any(|at| CFEqual(CFArrayGetValueAtIndex(names, at), action));
                    if !names.is_null() {
                        CFRelease(names);
                    }
                    if can {
                        pressed = AXUIElementPerformAction(element, action) == 0;
                        break;
                    }
                    let mut up: Ref = std::ptr::null();
                    AXUIElementCopyAttributeValue(element, parent, &mut up);
                    CFRelease(element);
                    element = up;
                }
            }
            for object in [element, app, action, parent] {
                if !object.is_null() {
                    CFRelease(object);
                }
            }
            pressed
        }
    }

    /// One window of the on-screen list.
    struct Window {
        id: u32,
        pid: i32,
        owner: String,
        bounds: Rect,
    }

    /// Windows of ordinary apps, front to back; `only` asks for one window by id.
    fn windows(only: Option<u32>) -> Vec<Window> {
        let mut found = Vec::new();
        // SAFETY: the list and everything read from it live until the release
        // below; every value is checked for null before it is read.
        unsafe {
            // On-screen only, without desktop elements; or the one window named.
            let list = match only {
                Some(id) => CGWindowListCopyWindowInfo(8, id),
                None => CGWindowListCopyWindowInfo(1 | 16, 0),
            };
            if list.is_null() {
                return found;
            }
            let number = |entry: Ref, key: Ref| -> Option<i64> {
                let value = CFDictionaryGetValue(entry, key);
                let mut out = 0i64;
                // 4 is kCFNumberSInt64Type.
                (!value.is_null() && CFNumberGetValue(value, 4, (&raw mut out).cast()))
                    .then_some(out)
            };
            for index in 0..CFArrayGetCount(list) {
                let entry = CFArrayGetValueAtIndex(list, index);
                let (Some(id), Some(pid), Some(0)) = (
                    number(entry, kCGWindowNumber),
                    number(entry, kCGWindowOwnerPID),
                    number(entry, kCGWindowLayer),
                ) else {
                    continue;
                };
                let mut bounds = Rect::default();
                let rect = CFDictionaryGetValue(entry, kCGWindowBounds);
                if rect.is_null() || !CGRectMakeWithDictionaryRepresentation(rect, &mut bounds) {
                    continue;
                }
                let mut name = [0u8; 256];
                let owner = CFDictionaryGetValue(entry, kCGWindowOwnerName);
                // 0x0800_0100 is UTF-8.
                let owner = if !owner.is_null()
                    && CFStringGetCString(owner, name.as_mut_ptr(), 256, 0x0800_0100)
                {
                    let end = name.iter().position(|byte| *byte == 0).unwrap_or(0);
                    String::from_utf8_lossy(&name[..end]).into_owned()
                } else {
                    String::new()
                };
                found.push(Window {
                    id: id as u32,
                    pid: pid as i32,
                    owner,
                    bounds,
                });
            }
            CFRelease(list);
        }
        found
    }

    extern "C" fn tapped(_proxy: Ref, _kind: u32, event: Ref, _info: *mut c_void) -> Ref {
        // SAFETY: `event` is the live event the tap was called with. Field 9 is
        // the key code (53 is Esc), field 42 the posting source's user data.
        unsafe {
            if !event.is_null()
                && CGEventGetIntegerValueField(event, 9) == 53
                && CGEventGetIntegerValueField(event, 42) != MARK
            {
                STOPPED.store(true, Ordering::SeqCst);
            }
        }
        event
    }

    /// Watch for the person's Esc for the life of the process, and say so once.
    fn watch_for_stop() {
        std::thread::spawn(|| {
            // SAFETY: a listen-only session tap for key-down events (mask bit 10);
            // the port, source and run loop belong to this thread until exit.
            unsafe {
                let port = CGEventTapCreate(1, 0, 1, 1 << 10, tapped, std::ptr::null_mut());
                if port.is_null() {
                    return;
                }
                let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
                CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
                CFRunLoopRun();
            }
        });
        std::thread::spawn(|| {
            let _ = std::process::Command::new("/usr/bin/osascript")
                .args([
                    "-e",
                    "display notification \"Press Esc to stop it.\" with title \"A bboxy seat is using this Mac's screen\"",
                ])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        });
    }

    const SHIFT: u64 = 0x2_0000;
    const CONTROL: u64 = 0x4_0000;
    const OPTION: u64 = 0x8_0000;
    const COMMAND: u64 = 0x10_0000;

    pub struct Mac {
        display: u32,
        width: u16,
        height: u16,
        buttons: u8,
        flags: u64,
        last_press: Option<(Instant, u16, u16, i64)>,
        /// The left button went down as an Accessibility press: its release and
        /// any drag are already spent.
        pressed: bool,
        /// The one app this screen is: its window, its process, the window's corner.
        target: Option<(u32, i32, Point)>,
    }

    impl Mac {
        pub fn open(app: Option<&str>) -> Result<Self, String> {
            // SAFETY: plain C calls with no pointers; the request calls only make
            // macOS show its own consent dialog for the responsible application.
            unsafe {
                if !CGPreflightScreenCaptureAccess() {
                    CGRequestScreenCaptureAccess();
                    return Err("desktop_local_permission: macOS has not allowed this app to record the screen. Allow it in System Settings, Privacy & Security, Screen & System Audio Recording, then call desktop.local() again".into());
                }
                if !CGPreflightPostEventAccess() {
                    CGRequestPostEventAccess();
                    return Err("desktop_local_permission: macOS has not allowed this app to control the computer. Allow it in System Settings, Privacy & Security, Accessibility, then call desktop.local() again".into());
                }
                let display = CGMainDisplayID();
                let (mut width, mut height) =
                    (CGDisplayPixelsWide(display), CGDisplayPixelsHigh(display));
                let mut target = None;
                if let Some(app) = app {
                    let all = windows(None);
                    let Some(window) = all.iter().find(|window| {
                        window.owner.eq_ignore_ascii_case(app)
                            && window.bounds.width >= 1.0
                            && window.bounds.height >= 1.0
                    }) else {
                        let mut open: Vec<&str> =
                            all.iter().map(|window| window.owner.as_str()).collect();
                        open.sort_unstable();
                        open.dedup();
                        return Err(format!(
                            "desktop_local_no_window: no app named {app:?} has a window on screen. Apps with one: {}",
                            open.join(", ")
                        ));
                    };
                    (width, height) = (window.bounds.width as usize, window.bounds.height as usize);
                    target = Some((
                        window.id,
                        window.pid,
                        Point {
                            x: window.bounds.x,
                            y: window.bounds.y,
                        },
                    ));
                }
                if width == 0 || height == 0 || width > 0xffff || height > 0xffff {
                    return Err(format!(
                        "desktop_local_unavailable: the screen reports {width}x{height}"
                    ));
                }
                watch_for_stop();
                Ok(Self {
                    target,
                    display,
                    width: width as u16,
                    height: height as u16,
                    buttons: 0,
                    flags: 0,
                    last_press: None,
                    pressed: false,
                })
            }
        }

        fn post(&self, event: Ref) {
            if event.is_null() {
                return;
            }
            // SAFETY: `event` is a live CGEvent this function owns and releases.
            unsafe {
                CGEventSetFlags(event, self.flags);
                CGEventSetIntegerValueField(event, 42, MARK);
                match self.target {
                    Some((window, pid, _)) => {
                        // A mouse event names the window it is over (fields 91 and
                        // 92); posted to a process it otherwise names none.
                        CGEventSetIntegerValueField(event, 91, window as i64);
                        CGEventSetIntegerValueField(event, 92, window as i64);
                        CGEventPostToPid(pid, event)
                    }
                    None => CGEventPost(0, event),
                }
                CFRelease(event);
            }
        }
    }

    /// ANSI virtual key for a character, so shortcuts reach the key they name.
    fn letter_key(character: char) -> Option<u16> {
        const KEYS: &str = "asdfhgzxcv\u{0}bqweryt123465=97-80]ou[ip\u{0}lj'k;\\,/nm.\u{0}\u{0}`";
        let character = character.to_ascii_lowercase();
        KEYS.chars()
            .position(|key| key == character && key != '\u{0}')
            .map(|at| at as u16)
    }

    fn special_key(keysym: u32) -> Option<u16> {
        Some(match keysym {
            0xff0d => 36,
            0xff09 => 48,
            0xff1b => 53,
            0xff08 => 51,
            0xffff => 117,
            0x20 => 49,
            0xff50 => 115,
            0xff51 => 123,
            0xff52 => 126,
            0xff53 => 124,
            0xff54 => 125,
            0xff55 => 116,
            0xff56 => 121,
            0xff57 => 119,
            0xffbe..=0xffc9 => {
                [122, 120, 99, 118, 96, 97, 98, 100, 101, 109, 103, 111][(keysym - 0xffbe) as usize]
            }
            _ => return None,
        })
    }

    impl Screen for Mac {
        fn size(&self) -> (u16, u16) {
            (self.width, self.height)
        }

        fn frame(&mut self) -> Result<Vec<u8>, String> {
            let (width, height) = (self.width as usize, self.height as usize);
            // SAFETY: the image and its data are created here, read within their
            // reported bounds, and released before returning.
            unsafe {
                let image = match self.target {
                    Some((id, pid, _)) => {
                        // The window may have moved: clicks follow its corner.
                        let Some(now) = windows(Some(id)).into_iter().next() else {
                            return Err("desktop_lost: the app's window is gone".into());
                        };
                        self.target = Some((
                            id,
                            pid,
                            Point {
                                x: now.bounds.x,
                                y: now.bounds.y,
                            },
                        ));
                        let null = Rect {
                            x: f64::INFINITY,
                            y: f64::INFINITY,
                            width: 0.0,
                            height: 0.0,
                        };
                        // This window only (8), without its shadow (1), in points (16).
                        CGWindowListCreateImage(null, 8, id, 1 | 16)
                    }
                    None => CGDisplayCreateImage(self.display),
                };
                if image.is_null() {
                    return Err(
                        "desktop_local_unavailable: macOS returned no image of the screen".into(),
                    );
                }
                let (wide, high, stride) = (
                    CGImageGetWidth(image),
                    CGImageGetHeight(image),
                    CGImageGetBytesPerRow(image),
                );
                let (bits, info) = (CGImageGetBitsPerPixel(image), CGImageGetBitmapInfo(image));
                let data = CGDataProviderCopyData(CGImageGetDataProvider(image));
                CFRelease(image);
                if data.is_null() {
                    return Err("desktop_local_unavailable: the display image has no pixels".into());
                }
                let bytes = std::slice::from_raw_parts(
                    CFDataGetBytePtr(data),
                    CFDataGetLength(data) as usize,
                );
                let usable =
                    bits == 32 && wide >= width && high >= height && bytes.len() >= stride * high;
                let mut pixels = vec![0u8; width * height * 4];
                if usable {
                    // A Retina image has more pixels than points: sample one per point.
                    let (step_x, step_y) = (wide / width, high / height);
                    // Byte order 32-little stores B, G, R, A; alpha-first stores A, R, G, B.
                    let (red, green, blue) = if info & 0x7000 == 0x2000 {
                        (2, 1, 0)
                    } else if matches!(info & 0x1f, 2 | 4 | 6) {
                        (1, 2, 3)
                    } else {
                        (0, 1, 2)
                    };
                    for row in 0..height {
                        let line = &bytes[row * step_y * stride..];
                        for column in 0..width {
                            let from = column * step_x * 4;
                            let to = (row * width + column) * 4;
                            pixels[to] = line[from + red];
                            pixels[to + 1] = line[from + green];
                            pixels[to + 2] = line[from + blue];
                        }
                    }
                }
                CFRelease(data);
                if usable {
                    Ok(pixels)
                } else {
                    Err(format!(
                        "desktop_local_unavailable: the display image is {wide}x{high} at {bits} bits a pixel, which this server does not read"
                    ))
                }
            }
        }

        fn pointer(&mut self, x: u16, y: u16, buttons: u8) {
            let corner = self
                .target
                .map_or(Point { x: 0.0, y: 0.0 }, |target| target.2);
            let at = Point {
                x: corner.x + x as f64,
                y: corner.y + y as f64,
            };
            let before = std::mem::replace(&mut self.buttons, buttons);
            // (mask bit, CGMouseButton, down, up, dragged) event types.
            let kinds = [
                (1u8, 0u32, 1u32, 2u32, 6u32),
                (4, 1, 3, 4, 7),
                (2, 2, 25, 26, 27),
            ];
            let mut changed = false;
            for (bit, button, down, up, _) in kinds {
                if (before ^ buttons) & bit == 0 {
                    continue;
                }
                changed = true;
                let pressed = buttons & bit != 0;
                let clicks = if pressed {
                    let clicks = match self.last_press {
                        Some((when, px, py, count))
                            if when.elapsed().as_millis() < 400 && px == x && py == y =>
                        {
                            count + 1
                        }
                        _ => 1,
                    };
                    self.last_press = Some((Instant::now(), x, y, clicks));
                    clicks
                } else {
                    self.last_press.map_or(1, |press| press.3)
                };
                match super::click(self.target.is_some(), bit, pressed, clicks, self.pressed) {
                    super::Click::Press => {
                        let pid = self.target.map_or(0, |target| target.1);
                        self.pressed = press(pid, at);
                        if self.pressed {
                            continue;
                        }
                    }
                    super::Click::Spent => {
                        self.pressed = false;
                        continue;
                    }
                    super::Click::Post => {}
                }
                // SAFETY: a null source is the documented default event source.
                let event = unsafe {
                    CGEventCreateMouseEvent(
                        std::ptr::null(),
                        if pressed { down } else { up },
                        at,
                        button,
                    )
                };
                if !event.is_null() {
                    // SAFETY: field 1 is kCGMouseEventClickState on a live event.
                    unsafe { CGEventSetIntegerValueField(event, 1, clicks) };
                }
                self.post(event);
            }
            for (bit, vertical, horizontal) in [(8u8, 1, 0), (16, -1, 0), (32, 0, 1), (64, 0, -1)] {
                if buttons & bit != 0 && before & bit == 0 {
                    // SAFETY: line units, two wheels, a null default source.
                    self.post(unsafe {
                        CGEventCreateScrollWheelEvent2(
                            std::ptr::null(),
                            1,
                            2,
                            vertical,
                            horizontal,
                            0,
                        )
                    });
                }
            }
            if !changed && !self.pressed {
                let held = kinds.iter().find(|kind| buttons & kind.0 != 0);
                let (kind, button) = held.map_or((5, 0), |kind| (kind.4, kind.1));
                // SAFETY: as above.
                self.post(unsafe { CGEventCreateMouseEvent(std::ptr::null(), kind, at, button) });
            }
        }

        fn stopped(&self) -> bool {
            STOPPED.load(Ordering::SeqCst)
        }

        fn key(&mut self, keysym: u32, down: bool) {
            let modifier = match keysym {
                0xffe1 | 0xffe2 => SHIFT,
                0xffe3 | 0xffe4 => CONTROL,
                0xffe9 | 0xffea => OPTION,
                0xffe7 | 0xffe8 | 0xffeb | 0xffec => COMMAND,
                _ => 0,
            };
            if modifier != 0 {
                self.flags = if down {
                    self.flags | modifier
                } else {
                    self.flags & !modifier
                };
                return;
            }
            let character = match keysym {
                0x20..=0xff => char::from_u32(keysym),
                0x0100_0000..=0x0110_ffff => char::from_u32(keysym - 0x0100_0000),
                _ => None,
            };
            let key = special_key(keysym).or_else(|| character.and_then(letter_key));
            if key.is_none() && character.is_none() {
                return;
            }
            // SAFETY: a null default source; the event is released by `post`.
            let event =
                unsafe { CGEventCreateKeyboardEvent(std::ptr::null(), key.unwrap_or(0), down) };
            // A shortcut is the key itself; plain text is the character, whatever
            // the keyboard layout.
            if let Some(character) = character
                && !event.is_null()
                && special_key(keysym).is_none()
                && self.flags & (COMMAND | CONTROL) == 0
            {
                let mut units = [0u16; 2];
                let text = character.encode_utf16(&mut units);
                // SAFETY: `text` points at `len` UTF-16 units alive for this call.
                unsafe { CGEventKeyboardSetUnicodeString(event, text.len(), text.as_ptr()) };
            }
            self.post(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// A screen whose person presses Stop after the first frame.
    struct Stopping(Fake, bool);
    impl Screen for Stopping {
        fn size(&self) -> (u16, u16) {
            self.0.size()
        }
        fn frame(&mut self) -> Result<Vec<u8>, String> {
            self.1 = true;
            self.0.frame()
        }
        fn pointer(&mut self, x: u16, y: u16, buttons: u8) {
            self.0.pointer(x, y, buttons)
        }
        fn key(&mut self, keysym: u32, down: bool) {
            self.0.key(keysym, down)
        }
        fn stopped(&self) -> bool {
            self.1
        }
    }

    // Stop ends the link while the client is still connected and still asking:
    // one frame is served, then the server returns with the client's pipe open.
    // The control is the same client on a screen nobody stops, which is served
    // until the client itself leaves.
    #[test]
    fn desktop_local_stop_closes_the_link() {
        let run = |screen: Box<dyn Screen + Send>, leave: bool| {
            let (reader, mut writer) = std::io::pipe().unwrap();
            let mut hello = b"RFB 003.008\n".to_vec();
            hello.extend_from_slice(&[1, 1]); // security None, shared
            hello.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 2, 0, 2]); // full update, 2x2
            hello.extend_from_slice(&[3, 0, 0, 0, 0, 0, 0, 2, 0, 2]);
            writer.write_all(&hello).unwrap();
            let served = std::thread::spawn(move || {
                let mut out = Vec::new();
                let screen: Box<dyn Screen> = screen;
                serve(Ok(screen), reader, &mut out, "t").map(|()| out.len())
            });
            if leave {
                std::thread::sleep(Duration::from_millis(300));
                drop(writer);
                return served.join().unwrap().unwrap();
            }
            let sent = served.join().unwrap().unwrap();
            drop(writer); // still open until the server had already returned
            sent
        };
        let frame = 4 + 12 + 2 * 2 * 4;
        let head = 12 + 2 + 4 + 4 + 16 + 4 + 1;
        assert_eq!(
            run(Box::new(Stopping(Fake::new(2, 2), false)), false),
            head + frame
        );
        assert_eq!(run(Box::new(Fake::new(2, 2)), true), head + 2 * frame);
    }

    // One app: a single left click presses, its release is spent; the whole
    // display, other buttons, double clicks and unpressed releases post events.
    #[test]
    fn desktop_local_one_app_click_presses_then_spends_its_release() {
        use Click::*;
        for (one_app, bit, down, clicks, pressed, want) in [
            (true, 1, true, 1, false, Press),
            (true, 1, false, 1, true, Spent),
            (true, 1, false, 1, false, Post),
            (true, 1, true, 2, false, Post),
            (true, 4, true, 1, false, Post),
            (false, 1, true, 1, false, Post),
            (false, 1, false, 1, true, Post),
        ] {
            assert_eq!(
                click(one_app, bit, down, clicks, pressed),
                want,
                "{one_app} {bit} {down} {clicks} {pressed}"
            );
        }
    }
}
